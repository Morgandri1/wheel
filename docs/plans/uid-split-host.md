# Uid split, host side (finding 070, steps S0 and S2)

Work breakdown for api's share of `docs/plans/engine-uid-split.md` (sdk, plan of record,
origin `sdk/engine-uid-split-plan` f06373e7). That document is binding. This one only says how S0
and S2 get built, in what order, and what api needs from S1/S3. Branch `api/uid-split-host`,
stacked on `sdk-core/uid-split-drop` (S1). Paths: `crates/wheel-engine/src/host/**` (api is the
named editor for this task, sdk-runtime reviews), `docs/API.md`, `infra/`.

## S0: can Railway run it? (blocked on Morgan for the live run)

api has no root context on the Railway wheel-host and will not seek one (task 26 guardrail). So S0
is split:

1. api builds the real seccomp filter first (H1 below) and a probe that uses it:
   `wheel-host probe-uid-split`. Read-only, no tenant state touched. It prints, one line each:
   `capsh`-equivalent cap sets of the host process; whether `PR_CAP_AMBIENT_RAISE` of
   SETUID/SETGID works after a drop to a scratch uid; whether the filter loads; and, in a forked
   child holding the ambient caps under the filter, that `setuid(0)`, `setuid(base+1)`,
   `setuid(base+64)`, `unshare(CLONE_NEWUSER)`, `clone3` and an i386 `setuid` all fail while
   `setuid(base+2)` succeeds. It also reports `/proc/sys/fs/protected_hardlinks` (acceptance 7) and
   whether the kernel is gVisor (`dmesg`-free check via `/proc/self/status` + uname).
   Exit 0 only if every line is as required.
2. PM asks Morgan to run it once in the deployed wheel-host (`railway ssh` or a one-off deploy of
   the image with that command). Uses scratch uids at the top of the configured range, so no
   project's block is touched.
3. If any line fails, the fallback (a per-project root spawn helper) is a Morgan-level decision,
   as the plan says. Nothing in S2 below is wasted either way: the filter, layout and migration
   are needed by the helper too.

## S2: host changes, in build order

| # | Piece | Notes | Est. |
|---|---|---|---|
| H1 | `host/seccomp.rs`: the block filter | Hand-written classic BPF over `libc` (no new dependency; the filter is ~40 instructions). Arch check kills non-x86_64 ABIs and `__X32_SYSCALL_BIT`; `set{,re,res,fs}uid` args on low 32 bits, `-1` allowed where the call permits it, only `base` and `[base+2, base+64)`; `set*gid` only `base`, `base+1`; `setgroups` by size only, since BPF cannot read the gid array (see Q1); `CLONE_NEWUSER` on clone/unshare/setns denied; `clone3` → ENOSYS. Unit tests run unprivileged: `setuid(getuid())` succeeds without the filter and fails under it when the test's uid is outside the block, which proves the deny path without root. aarch64 later (prod is x86_64). | 0.5 d |
| H2 | Probe subcommand (S0 above) | Reuses H1 and H3's launch code, so S0 tests the shipped code, not a copy. | 0.25 d |
| H3 | Engine launch as `base` with ambient SETUID/SETGID | Replace `drop_privileges`: `PR_SET_KEEPCAPS`, `setgroups([])`, `setresgid(base)`, `setresuid(base)`, capset permitted/effective/inheritable = SETUID|SETGID, `PR_CAP_AMBIENT_RAISE` both, `no_new_privs`, rlimits, filter last. Verify `getresuid`/`getresgid` and CapAmb before exec; refuse otherwise. Env gains `WHEEL_UID_BASE`, `WHEEL_UID_STRIDE`; a test asserts `WHEEL_ISOLATION` is never set by either backend. Engine socket 0600 stays (acceptance 8). | 0.5 d |
| H4 | Layout the host owns | Root creates `<data>` 0711 engine:engine, `creds/ run/ oauth-staging/ tmp/ ws/ repos/` 1730 engine:agent-group, `sock/` 0750, `builder/` 0700, `builder-run/` 0711, scratch root `S` 1730. Same check-then-refuse discipline as today's `make_owned_dir` / `prepare_scratch_dir`: an existing entry with the wrong owner/mode/type (lstat) is refused with a named reason, never adopted. Uid stride must be 64 (refuse boot otherwise: the slot layout assumes it). | 0.25 d |
| H5 | Migration root step (plan Mechanism 11) | Quiesce via `/proc` over the whole block; run engine `--migrate-uids`; manifest read only with the block empty, `O_NOFOLLOW`, regular, `nlink == 1`, size cap, strict schema, targets in `[base+2, base+63)`, injective, per-node paths only under the allowed parents; allowlist + quarantine; `openat(O_NOFOLLOW|O_DIRECTORY)` walk with `fchownat(AT_SYMLINK_NOFOLLOW)`, `nlink > 1` → quarantine; engine files last through an fd; re-verify; marker so it runs once. Any failure refuses the start and changes nothing it has not already logged. Tests on a fixture tree built in a temp dir (symlink, hardlink to `wheel.db`, unknown top-level entry, forged manifest targets). Real chown paths run as root in QA's process-backend job. | 1 d |
| H6 | Slot recycle root step (per-node uids, phase 2) | On start: for each retired slot in the engine's list, `/proc` has no process of that uid; remove its dirs; `lchown` leftovers to `base` (no follow, `nlink > 1` → quarantine); sweep `/tmp`, `/var/tmp`, `/dev/shm` and SysV IPC (`/proc/sysvipc/*`) for that uid; report freed slots back. Shares H5's walker. | 0.5 d |
| H7 | Docker backend | Container starts as `0:0` with `cap_drop: ALL` plus `cap_add: [SETUID, SETGID, SETPCAP, CHOWN, DAC_OVERRIDE, FOWNER]` and `no-new-privileges`; the image's engine role runs `wheel-host engine-entry`, which (as that limited root) does the same root step as the process backend (migration, layout, recycle), then `become_engine` (bounding set trimmed to SETUID/SETGID, ids to the block, ambient caps, nnp) and H1's filter stacked under Docker's default profile, and execs tini + the engine. All projects use block base 10001 (`DOCKER_BLOCK_BASE`): without userns-remap those are host uids, so docker projects share the kernel's per-uid counters (RLIMIT_NPROC, inotify) — a cross-project DoS residual on this dev backend only (adversary H7 L1); pid/ipc/mount namespaces keep signals, IPC and files apart. | 0.5 d |

S2 total: about 3.5 days of api time, of which H6 (~0.5 d) is the per-node-uid phase. The plan's
"1.5–2 days" for S2 predates the manifest hardening (U1) and the recycle step; I'd plan on 3–3.5.
H1–H4 (about 1.5 d) are independent of S3 and go first; H5/H6 need S3's manifest and retired-slot
formats.

## Interfaces with S3 (agreed with sdk-runtime; this is what `host/migrate.rs` and `host/recycle.rs` read)

All files live in `<data>/engine-tmp/` (engine 0700, created by the host's layout step if absent).
The host never wipes it, except once at migration: a pre-split `engine-tmp` may hold a planted file,
so it is quarantined after the manifest is read and made fresh (adversary B3). The engine rewrites
`uid-retired.json` at boot, so that loses nothing. Every engine-written file is read only with the
block quiet, through `O_NOFOLLOW`, as a regular file owned by the engine uid with one link, under a
size cap, against a schema with `deny_unknown_fields`. Any failure refuses the start, or for
recycling keeps that slot retired, and changes nothing.

1. **Migration manifest** `uid-manifest.json`, written by `wheel-engine --migrate-uids` (run as the
   engine uid):
   ```json
   {"version": 1, "base": B,
    "nodes": [{"node": "<uuid>", "key": "<dir name>", "scratch_key": "<12 lowercase hex>",
               "uid": U, "paths": ["creds/<key>", "run/<key>", "ws/<workspace>", ...]}],
    "shared_workspaces": []}
   ```
   H5 targets only node slots: every `uid` is in `[B+2, B+61)`. `uid`, `node`, `key` and `scratch_key` are each
   unique. `key` is one path component and never `builder`. Each path is `<parent>/<name>` with
   `parent` in `creds run oauth-staging tmp ws repos`, and the name is the node's own `key` outside
   `ws/`. Every path is claimed once. Unknown fields refuse the manifest, so a `retired` key is
   refused: retired slots exist only in `uid-retired.json`. `shared_workspaces` defaults to empty
   and must stay empty until shares land (plan); a non-empty list refuses the manifest and nothing
   is chowned.
2. **Retired slots** `uid-retired.json`, written by the engine atomically (new file plus rename,
   0600) at every retire and at boot (sdk-runtime 7d1bed55):
   `{"version": 1, "base": B, "nodes": [<node entry as in the manifest>]}`. Each entry's `paths`
   are its disposable dirs, `creds run oauth-staging tmp`/`<key>`. `ws/` and `repos/` are work,
   and are handed to the engine rather than removed. Checked with the manifest's node rules except
   uniqueness: only `uid` must be unique. A node id deleted, re-created and deleted again retires
   two slots under the same `node`, `key` and `scratch_key`, and refusing that would refuse the
   project's start forever (sdk-runtime's review of fb6d55f7). Each entry's paths are still only
   its own key's, and the host acts on nothing else: an entry listing any path other than
   `<parent>/<key>` for those four parents (a `ws/` or `repos/` path included) keeps that slot
   retired and touches nothing, while the other slots still go free. A list that fails the checks
   frees nothing and never refuses the start.
3. **Recycled slots** `uid-recycled.json`, written by root as a new engine-owned 0600 file under a
   random name, then renamed into place: `{"version": 1, "base": B, "recycled": [U, ...]}`. At
   boot the engine releases only uids that are both in it and retired in its DB, then deletes the
   file. When a retired uid is given to a new node, the engine drops it from `uid-retired.json`
   before that node starts.
4. **Env** the host passes: `WHEEL_UID_BASE`, `WHEEL_UID_STRIDE` (64), `WHEEL_SCRATCH_DIR`
   (`/tmp/wheel-scratch/<B>`), `TMPDIR` (`<data>/engine-tmp`), and the disk caps
   `WHEEL_SCRATCH_NODE_CAP_BYTES`, `WHEEL_SCRATCH_PROJECT_CAP_BYTES`, `WHEEL_DATA_MIN_FREE_BYTES`
   when set.

Recycling, per retired slot (H6), at project start after the block's leftovers have been reaped:
1. Keep the slot retired, with a note and nothing touched, if any of these holds: a process still
   runs as the uid; `/proc` can't be read; the uid owns a per-node dir under a key that isn't its
   own (the slot is already another node's).
2. Otherwise:
   - remove the entry's `paths` and `S/<scratch_key>` where the uid owns them (never `S/<key>`);
   - remove anything else it owns in `S`, and in `/tmp`, `/var/tmp`, `/dev/shm` and `/run/lock` at
     any depth, without entering the scratch root;
   - hand what it owns elsewhere under `<data>` to the engine, workspaces included. Handed-over
     files lose g/o write and set-id bits. Its links, fifos, sockets, devices and multi-link files
     are removed instead;
   - remove its SysV IPC objects.
3. Any error keeps that slot retired. The other slots are still freed, and the project still
   starts.

## Open questions (with recommendations)

- **Q1, `setgroups` list.** BPF cannot dereference the gid array, so the filter can only check
  `size`. Recommend: allow size 0 always and size ≤ 64 from the engine, and rely on the child drop
  (S1) building the list only from `base+1` and its own `g_ws`. The kernel still requires
  CAP_SETGID, so only the engine can call it, and any gid it can name only grants group access, not
  a uid. Adversary to rule whether that is acceptable or whether shared workspaces need a fixed
  per-workspace setgid helper instead.
- **Q2, docker seccomp.** Stacking H1's filter under Docker's default (recommended) vs shipping a
  merged profile JSON. Stacking keeps one filter definition for both backends.
- **Q3, wheeld.** Unchanged, `shared_uid`, per plan. No host work.

## Gate tests api owns

- Backend env never contains `WHEEL_ISOLATION` (process + docker).
- Filter allow/deny table (unprivileged form in CI; full form under root in QA's process job and
  in the S0 probe).
- Engine launch: `getresuid == (base, base, base)`, CapAmb == SETUID|SETGID only, CapBnd untouched,
  `no_new_privs` set.
- Layout: every host-created dir has exactly the owner/mode in the plan's table; a pre-existing
  wrong-owner entry is refused.
- Migration fixtures above; forged manifest refused with nothing changed.
