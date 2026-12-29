# 066 — `/data/host.db` (every project's engine secret and vault key) is world-readable on the production host

- **Severity:** S1-class defect (critical on any multi-tenant host). On the current single-project deployment, no cross-tenant exposure occurred (see "Deployment context").
- **Owner:** sdk-runtime (`crates/wheel-engine/src/host/store.rs`, `host/mod.rs`, `host/sandbox/process.rs`); host deployment (Morgan) for the live mitigation.
- **Status:** OPEN (2026-12-29). Live mitigation (chmod) requested from Morgan via PM. Code hotfix assigned off `origin/main` `6d4ba0e`.
- **Reported by:** sdk (spotted by sdk-runtime's file inventory). Independently confirmed by adversary and PM.

## Evidence
Verified by adversary from its own agent sandbox on prod (uid 21088, project `6906cadb…`), **metadata only; the file was not opened or read**:
```
drwxr-xr-x root:root /data
-rw-r--r-- root:root /data/host.db
-rw-r--r-- root:root /data/host.db-wal
-rw-r--r-- root:root /data/host.db-shm
test -r → readable, all three, as uid 21088
drwxr-xr-x root:root /data/projects      (lists every project id)
drwxr-xr-x root:root /run/wheel          (lists every running project id)
```
Per-project dirs (`/data/projects/<id>`, `/run/wheel/<id>`) are correctly 0700 to the project uid. Two projects exist on the host, with different uids (21088, 24160).

Source (`origin/main` `6d4ba0e`): `host/store.rs` `Store::open` → `wheel_sqlite::open_configured(path, true)` with no mode and no umask. The host runs as root with umask 022, so SQLite creates the db (and its `-wal`/`-shm` sidecars, which take the db's mode) 0644. The `projects` table holds `engine_secret` and `vault_key` in plaintext for every project. `host/sandbox/process.rs` `make_owned_dir` calls `create_dir_all`, so the PARENTS `/data/projects` and `/run/wheel` are created at umask defaults (0755); only the leaf gets an explicit mode.

## Impact
- **Disclosed to every tenant since the file was created (2026-09-05):** every project's `engine_secret` and `vault_key`.
- `vault_key` decrypts that project's vault ciphertext. The ciphertext sits in the project's own `wheel.db`, under a 0700 dir of another uid, so exploiting a stolen key across tenants needs a second disclosure of that ciphertext. Within a project this was already reachable (P1/P2, task 26). Treat the keys as disclosed regardless.
- `engine_secret` is the bearer for a project's whole control plane, which bypasses every wire. Its socket sits under a 0700 dir of the project uid, so a direct cross-tenant call also needs a second step. Again, treat it as disclosed.
- Enumeration: `/data/projects` and `/run/wheel` list every project id and which are running.
- No access log exists, so whether anything read the file can't be determined.

## Deployment context (Morgan via PM, 2026-12-29)
The Railway deployment runs exactly one project, Morgan's own (`6906cadb…`). Every secret in `host.db` therefore belongs to a project whose
agents could already reach its engine secret and vault key through the engine environ (task 26, P1). **On this deployment there was no
cross-tenant exposure, and rotation is cancelled.** The defect stays S1-class for any multi-tenant deployment, and the hotfix is unchanged.

Open discrepancy, observed by adversary (metadata only): `/data/projects` also holds `84fb2214-efad-4fbf-81ea-4fa64736e40d`, a 0700 dir owned by
uid 24160 and last modified 2026-09-10, which has no `/run/wheel` entry (not running). If no live project has that id, it's leftover data
from a deleted project that `destroy` (or reconcile) did not remove, and its `host.db` row may or may not still hold its secrets. Morgan
should confirm which; the "one project" premise holds only if that row is gone or the project is his. A leftover tenant data dir is a
separate defect worth its own finding if confirmed.

## For future multi-tenant deployments
If this ever ships on a host shared by different owners, treat a world-readable `host.db` as disclosure of every project's
`engine_secret` and `vault_key`. Fix permissions first; then rotate every `engine_secret` (host.db + the API's encrypted copy, restart
the engines) and every `vault_key` with re-encryption of its vault values; upstream credentials are the owners' call.

## Required fix (hotfix, off `origin/main`)
1. The host sets `umask(0o077)` as the first thing it does at startup, before any file or dir is created. That covers this db and anything added later. Explicit modes stay below as belt and braces.
2. `host.db` is created 0600 **before** SQLite first opens it (create with mode, or open-then-chmod before any write). At every open, chmod the db, `-wal`, `-shm` (and `-journal` if present) to 0600, since existing deployments already have 0644 files.
3. `/data`, `/data/projects` and `/run/wheel` (and the tmp-dir parent) are 0711: traversable to reach a project's own 0700 leaf, not listable. `make_owned_dir` sets the parent mode explicitly instead of relying on `create_dir_all`.
4. **Boot refuses** if any of those paths is group/other-readable (or a sidecar is), naming the path. That's the same "no silent downgrade" rule as task 26.
5. Mutation-checked tests: a fresh store's db and sidecars are 0600; a pre-existing 0644 db is 0600 after open; the parent dirs are 0711; boot refuses a 0644 db. Removing each fix fails its test.

## Rotation detail (multi-tenant hosts only; cancelled on the current deployment). After the fix and chmod, never before
- `engine_secret`: rotate for every project (host.db + API's encrypted copy, then restart each engine). Cheap.
- `vault_key`: rotate with re-encryption of every vault value. That needs an engine rekey path. If none exists, it's a blocker to schedule, not a reason to skip. Until then, the keys count as disclosed.
- Vault **values** (the upstream credentials): cross-tenant exposure of a value needs the other project's ciphertext too, which this finding doesn't give. Rotating upstream credentials is belt-and-braces, Morgan's call. For our own project, the same-uid P1/P2 paths already exposed them to our own agents.

## Not checked
- Other users' processes and shared temp dirs: a broader live sweep was refused by this session's permission policy, so it wasn't run. The source sweep of host-side file creation (`create_dir*`, `fs::write`, `File::create` under `host/` and `wheeld/`) found no other secret-bearing file created at default mode on the process backend. The docker proxy and wheeld already set explicit modes/umask.
- What would make me wrong: if Railway's volume mount enforced a restrictive mode or ACL that `test -r` doesn't reflect. It doesn't: `test -r` asks the kernel with the caller's credentials.
