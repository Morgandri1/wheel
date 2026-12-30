# Engine uid split (finding 070)

Status: plan. Owner: sdk (integration). PM ruling: top priority for sdk-runtime and api.

## Problem

On every backend the engine and every agent, script and MCP child run as one uid. The engine's state
(`wheel.db` and its `-wal`/`-shm`, script run dirs) is writable by that uid, and every wire check reads
that state. An agent that writes the database directly can give itself any wire, including a vault
read, and the engine then decrypts the secret for it. Wire enforcement, task 31 inject and
`may_write_scripts` all rest on agents being unable to edit engine state.

## Goal

The engine runs as a uid that no child ever runs as. Children run as a separate agent uid.

| Path | Owner | Mode |
|---|---|---|
| `<data>` (`/data/projects/<P>`) | engine | 0711 |
| `wheel.db`, `-wal`, `-shm`, vault material | engine | 0600 |
| `scripts/` and each run dir | engine | 0755 dirs, 0644 files (readable by the script, never writable) |
| `agents/` (per-node HOME, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, token files) | agent | 0700 |
| `ws/` (workspaces), `CARGO_HOME` | agent | 0700 |

There is no agent-writable ancestor of anything the engine owns, and no agent-writable ancestor of a
script run dir.

## Mechanism

1. **Uids.** Each project already owns a block of `UID_STRIDE` (64) uids from `base`. The engine
   runs as `base`, and children run as `base + 1` (gid likewise). The host passes
   `WHEEL_AGENT_UID`/`WHEEL_AGENT_GID` to the engine. The engine refuses to start in process or
   docker mode if they are missing, equal to its own uid, or outside its block.
2. **Privilege to drop.** The engine keeps exactly `CAP_SETUID` and `CAP_SETGID`, ambient across
   exec, and nothing else (contract §2). The host sets them with `PR_SET_KEEPCAPS`, its own uid drop,
   then capset plus `PR_CAP_AMBIENT_RAISE`. `no_new_privs` stays on.
   - Because `CAP_SETUID` is unrestricted, the host also installs a **seccomp filter** before exec.
     `setuid`/`setreuid`/`setresuid`/`setfsuid` and the gid equivalents are allowed only with
     arguments in `{base, base+1}` (or -1 where the call allows it); `setgroups` only with size 0.
     Anything else returns EPERM.
   - The engine cannot become root or another tenant even with a bug. The filter is inherited by
     every child.
   - Alternative, kept if the spike says seccomp is unavailable on Railway: a root helper per
     project, reached over a socketpair, that only ever spawns as `base + 1`. It is more code, and
     only the fallback.
3. **The single drop point.**
   - `wheel_kernel::spawn::child_command` is already the only way a child is built, and a test
     enforces that. It gains the `pre_exec` drop:
     1. `setgroups([])`;
     2. `setgid(agent_gid)`, then `setuid(agent_uid)`;
     3. verify `getuid`/`geteuid`;
     4. clear the ambient and permitted caps.
   - The drop is mandatory when the engine was started with an agent uid. Without one, which is
     only valid for single-uid wheeld, it is a no-op, and the engine reports
     `isolation: shared_uid` on `/v1/engine`.
4. **Engine-owned vs agent-owned creation.**
   - The engine never chowns anything.
   - The host (root) creates `<data>/agents` and `<data>/ws` owned by the agent uid at project
     start.
   - Per-node dirs inside them are created by a short child via `child_command`, so they are born
     agent-owned.
   - Script run dirs are written by the engine as itself (engine-owned, read-only to the script).
5. **Scripts.**
   - Python runs with `-I` and node without `NODE_PATH`.
   - `HOME` is a fresh per-run dir owned by the agent uid, outside `scripts/`, and the cwd is the
     run dir.
   - This is task 26's d54d896 rule, landing here rather than on the plan branch.
6. **Migration (existing projects).**
   - On the first start after upgrade the host (root) does three things:
     1. chowns the existing `ws/`, the per-node config dirs and `CARGO_HOME` to the agent uid;
     2. moves anything agent-owned that sits under an engine-owned path;
     3. sets `wheel.db*` to 0600 and `<data>` to 0711.
   - It is idempotent, logged, and a failure refuses the start with a named reason.
   - The rollback floor (task 31 D1) covers downgrade: an older binary would run children as
     `base` again. The floor's feature probe gains `uid-split`, and a rollback below it needs the
     logged override.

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
  reports `uid == base+1` and `CapEff == 0`.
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
   or writable by the agent uid. This is checked at boot and in CI. (sdk-runtime; api creates the dirs
   with the right owners.)
6. No symlink is followed when the engine writes into an agent-owned dir (creds dirs, token files,
   workspaces, script-run inputs). Use `openat` with `O_NOFOLLOW` from a held directory fd, or write from
   a child already dropped to the agent uid. (sdk-runtime; sdk-harness for harness-written files.)
7. `fs.protected_hardlinks=1` is checked at engine start; the engine refuses to start without it.
   (sdk-runtime)
8. The engine stays non-dumpable, and its control socket stays 0600 and engine-owned.
   `WHEEL_ENGINE_SECRET` and the vault key never appear in an agent's env or in any agent-readable
   file. (sdk-runtime; api for the socket path and env handed over at spawn)

QA test: as the agent uid, `INSERT` into `node_tokens` and into `wires` fails with EACCES/EPERM, and no
forged token or wire resolves.

## What this does NOT close (needs a ruling)

With one shared agent uid, agents can still read each other's:
- `/proc/<pid>/environ`, which holds injected vault values;
- token files;
- credential dirs.

So agent A can still use agent B's wires and see B's secrets. Morgan's requirement (a), "agents
cannot read secrets except through their own wires", therefore holds against the ENGINE after this
change, but not between agents.

**Per-node uids** (`base + 1 + slot`, slot ≤ 62) close it. Once the drop mechanism above exists, the
extra work is:
- slot allocation;
- group-shared workspaces (setgid dirs, project gid);
- the seccomp range widened to the block.

That is about one more day. Recommendation: build the shared agent uid first (it fixes 070), and
per-node uids as phase 2 in the same release batch, unless PM and Morgan explicitly accept the
cross-agent gap.

## Ownership and order

| Step | Who | Paths |
|---|---|---|
| S0 spike: Railway grants seccomp + ambient caps under the host's root (`capsh --print`, a test seccomp load) | api, using only access api already has | none |
| S1 drop in `child_command`; agent uid/gid in kernel config; `isolation` on `/v1/engine` | sdk-core (spawn.rs, config.rs), reviewed by sdk-runtime | crates/wheel-kernel |
| S2 host: engine as `base` with ambient SETUID/SETGID + seccomp; `agents/`/`ws/` creation; migration; docker cap_add + profile | api (named editor of `crates/wheel-engine/src/host/**` for this task), reviewed by sdk-runtime | crates/wheel-engine/src/host |
| S3 engine: boot refusal, file modes, per-node dir creation via child, script run layout (`-I`, HOME), gate tests, floor feature `uid-split`, `uids_prove_isolation` rewrite | sdk-runtime | crates/wheel-engine (not host/), crates/wheeld, std-extensions supervisor |
| S4 harness: verify claude/codex run with HOME/config under `agents/` as the agent uid; nothing writes under engine paths | sdk-harness | std-extensions harness |
| Review | adversary (070 conditions), QA (gate tests + process-backend integration) | |
| Release | PM batches it with other engine/host changes (board restart) | |

Base: origin/main 257b727a. Branches: `sdk-core/uid-split-drop`, `api/uid-split-host`,
`sdk-runtime/uid-split-engine`, stacked in that order and integrated by sdk as one range.

Estimate: S0 half a day. S1 half a day. S2 and S3 1.5–2 days each, in parallel after S1. Review and
QA 1 day. About 3–4 working days to a reviewed range, plus about 1 day for per-node uids if ruled in.

Trusted script mode and t31-park wait behind this. The rest of task 31 (inject) can still be reviewed
in parallel, but it means little until this lands.
