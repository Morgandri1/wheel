# Deploying the uid split (finding 070)

The first start of each project after this release migrates its data dir to the split layout,
once. This runbook is for `wheel-host` with `SANDBOX_BACKEND=process` (Railway) and `docker`.
wheeld (`WHEEL_ISOLATION=shared_uid`) does not migrate.

## What every project start does, in order

1. **Disk.** The data volume must have free at least `repos/ × (1 + git workspaces) + 8 MiB per
   node + 256 MiB` (`host/migrate.rs` `space_needed`). Below that, the start is refused with
   `migration_disk_low`, and nothing is changed.
2. **Preflight.** `wheel-engine --migrate-uids --check` runs as the project's engine uid, with the
   engine's own environment (never on a command line). It is read-only and writes nothing. If it
   exits non-zero, the start is refused, and the refusal carries the engine's report (up to
   4 KiB). Nothing is stopped or changed.
3. **Quiesce.** No process of the project's uid block may be alive, and `/proc` must be readable.
   Otherwise the start is refused.
4. **Migrate.** `wheel-engine --migrate-uids` writes `engine-tmp/uid-manifest.json`. If any node's
   copy fails, the engine refuses whole and exits non-zero, and the host changes nothing. Root then
   does the following:
   - checks the manifest;
   - quarantines every name that cannot exist before the split into
     `<data>/.quarantine-host-<uuid>/` (engine 0700). This includes every `repos/` child that no
     node claims: worktree branches, stashes and indexes live there, so it is never deleted;
   - re-owns the claimed per-node dirs (no-follow, one entry at a time);
   - deletes the old shared caches (`.cargo`, `.rustup` …) as the engine uid;
   - writes the root-owned `.uid-split` marker last.
   - **Back-off (plan U4).** If step 2 or 4 refuses with `migration_workspace_failed`, root
     records `<data>/.uid-split-refused` (its own single-link file) and no start re-runs the
     copies until the back-off passes: 5 minutes, doubling per refusal, at most a day. Until then
     every start (reconcile, user, the API's retry, docker's restart policy) is refused at once with
     the recorded reason, and `GET /host/v1/projects/:id` reads `status: error` with the reason in
     `last_error` (process backend). To retry sooner after fixing the data, the operator deletes
     that file. A migration that goes through removes it.
5. **Every start after that:**
   - the layout is checked;
   - `wheel.db`, `-wal`, `-shm` and `-journal` must be the engine's, regular files with one link,
     mode 0600;
   - retired slots are recycled;
   - then the engine starts.

## Release steps

1. Before deploying, run the host's self-probe on the target image (`/host/v1/healthz` →
   `uid_split_probe`). Every line must PASS. Read the `residuals` too: G1 and the per-uid
   `RLIMIT_NPROC`.
2. Deploy in a quiet window. The host restarts every engine.
3. After the boot, list the projects whose start was refused. Their status is `error`, and their
   `last_error` begins `refusing to start:`. A refused project is untouched; the migration has not
   run on it.
   - `the uid split cannot place this board`: the preflight report names the node. Fix the board
     (e.g. too many nodes for the 59 slots), or roll back.
   - `migration_disk_low`: grow the volume, then start the project.
   - `pid … still runs in the project's uid block`: a process survived the reap. Find it and stop
     it, then start the project.
4. **Rollback.** Redeploy the previous image. Projects whose start was refused were not changed,
   so the old host runs them as before. Projects that did migrate do NOT run on a pre-split host:
   their data dir is 0711 and their files belong to slot uids. Roll back only before any project
   has migrated, or restore those projects from the pre-deploy volume snapshot. **Take that
   snapshot before step 2.**
5. Migrated projects log a warning: before the split, every agent could read every other agent's
   credentials. Re-issue OAuth/API credentials in `creds/` and rotate vault values.

A refusal stops only the project it names. The other projects start; one board the split can't
place doesn't take every tenant down.
