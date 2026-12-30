# Deploying the uid split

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
   - **Held, not retried (plan U4).** If step 2 or 4 refuses with `migration_workspace_failed`
     (the engine names every failing workspace in one error), root records the refusal and the
     project is held. Process backend: the record is in host.db (`projects.migrate_backoff`), root's
     own, which nothing in the data dir can reset. Docker backend, which has no host.db: in
     `<data>/.uid-split-refused` (root's single-link file); a named residual, since the engine owns
     that dir and can delete the file to lift the hold. Held means: no start
     nobody asked for migrates it again. That covers the boot reconcile and docker's restart policy;
     each is refused at once with the recorded reason, and nothing is copied. Only an explicit start
     (`POST /host/v1/projects/:id/start` or `/restart`, which is what the UI's start and the API's
     start route call) retries, and not until 30 s after the last refusal, doubling with each refusal
     up to 30 min, so a double submit or the API's own retry of that call does not run the copies
     twice. `GET /host/v1/projects/:id` reads
     `status: error` with the reason in `last_error` (process backend). A migration that goes
     through removes the record. Docker backend (local dev only): the host cannot reach the volume,
     so an explicit start does not lift the hold there; delete the file in the volume to retry.
   - **Timeout.** `--migrate-uids` (and `--check`) get their own limit, `WHEEL_MIGRATE_TIMEOUT_SECS`
     (host config, default 1800), apart from the start timeout: the migration copies one git store
     per git node. Past it the host kills the migration's whole process group, the engine's staging
     is discarded, and the project is held exactly as above with `migration_timeout`. Raise the
     limit for a large board, then start the project explicitly.
5. **Every start after that:**
   - the layout is checked;
   - `wheel.db`, `-wal`, `-shm` and `-journal` must be the engine's, regular files with one link,
     mode 0600;
   - retired slots are recycled;
   - then the engine starts.

   Named residual of recycling: a retired uid's files are swept from the shared temp dirs
   only down to a depth cap, and past a cap on how many other uids' entries one sweep visits.
   Anything it left beyond those caps survives, and the slot is freed anyway, so the project's next
   node given that uid inherits it. A slot is never kept retired for this, since then other tenants'
   files could pin it. Blocks are never reissued to another project, so this stays inside one
   project. A log line `stopped sweeping … after … entries of other uids` marks the second case.

## If a migration is interrupted

A host stop, a kill or a timeout can end a migration between the engine's step and root's. Start the
project again with the NEW image: the retry finishes the job.

- Root stores its pre-migration snapshot of `repos/` once, before the engine's step (process backend:
  `projects.migrate_snapshot` in host.db; docker: root's `<data>/.uid-split-snapshot`), and the engine
  journals every private git store it stages (`engine-tmp/repos-journal.json`). The retry reuses both, so
  the stores the interrupted run made are handed to their nodes, and anything planted is still quarantined.
- Only if root's stored snapshot is gone (the docker file was removed, or host.db was lost or restored
  without it) does the retry quarantine the private stores the interrupted run made
  (`repos/.quarantine-…`). The affected agents re-clone, or the operator restores the store from the
  quarantine.
- **Do not roll back between the interruption and the retry.** If you did, or agents ran in the meantime,
  clear the stored snapshot and the journal before retrying: the retry then quarantines every private store
  and the agents re-clone.
  - Process backend: stop the project, then as root on the host, with the host's environment, run
    `wheel-host migrate-reset <project id>`. It refuses (exit 1, with a reason) a project the host is set to
    run or whose uid block still has a live process, and prints what it cleared: host.db
    `migrate_snapshot`, `engine-tmp/repos-journal.json` and `.uid-split-snapshot`. It takes no lock against
    the serving host, so leave the project stopped until it has finished.
  - Docker: stop the project and delete the two files inside a throwaway container that mounts only that
    project's volume, so a link an agent planted cannot point anywhere else:
    `docker run --rm -v <volume>:/d alpine rm -f /d/.uid-split-snapshot /d/engine-tmp/repos-journal.json`.

  Never delete a `repos/<node>` by hand: a workspace already repointed into it has its only up-to-date
  branches there.
- A `wheel.db-wal` that does not fit `wheel.db` is set aside, not opened: `--check` passes and its report
  says `WARNING: database_log_set_aside`, and the run renames `wheel.db-shm` and `wheel.db-wal` to
  `….set-aside-<uuid>` (0600, kept). Whatever only that log held is not in the migrated board.

## Taking a private repository away from an agent

A node that has borrowed from a git mirror keeps reading it: the mirror's path is a bearer capability to
that repository's future objects for any node in the project that learns it. Removing the agent's vault
wire stops its fetches only. Rotating the credential's value does not help, since the mirror is keyed by
the credential's name. To end access, either point the workspace at a different vault/key name (a new
mirror; the old one stops updating only once no workspace in the project uses that url and vault/key
name, and nodes that borrowed it keep what it holds), or delete
`mirror/<key>` as the fetch uid while no node that borrows from it is running.

## Release steps

0. **Preflight: `wheel-host migrate-check`, and any FAIL blocks the release.** It runs
   `wheel-engine --migrate-uids --check` as each project's engine uid, for every project whose data
   dir is still before the split, using the host's own environment and `host.db` (no secret on a
   command line). The engine opens its database read-only and writes nothing, so it is safe
   against live projects. It prints `PASS <id>`, or `FAIL <id>` with the engine's report
   indented, then `N project(s) checked, M would refuse`, and exits 1 if any project would refuse.
   The subcommand ships in the new image, so run it from the new image as root against the
   production data: on Railway, on a service started from the release image with a restored copy
   of the pre-deploy volume snapshot (see Rollback), with the host's variables. Paste the
   output into the release notes. For each FAIL, fix the board the report names (or exclude that
   project), and run it again until every line is PASS. Without the preflight, the deploy still
   refuses each such project at its start and leaves it untouched (see "Held"), but the release
   gate is the preflight.
   - **Run `--check` with the project stopped:**
     the engine and every agent down, and the host reporting `stopped`. On a running project,
     `--check` is advisory only. Before the split an agent shares the engine's uid and can change the
     database or its log between the check and the migration, so a clean `--check` proves nothing
     about the run that follows, and a failing one may be one an agent caused. The migration itself
     waits for the project to be quiet, then reads and judges everything again. Never skip that, or
     treat its refusal as a false alarm, on the strength of an earlier `--check`.
   - **Re-store the Builder credential after the deploy.** The migration never carries the old
     `creds/builder` token over: it is quarantined (the host logs "the old Builder credential;
     re-store the Builder credential"), so every project that had a Builder needs its credential
     stored again before the Builder works.
   - **Set `vault_ref` on private git workspaces.** The preflight lists every git workspace without
     a `git.vault_ref` as INFO, "fetched anonymously". That is fine for a public repo. A private
     repo stops fetching after the split until the operator sets `vault_ref` on that workspace AND
     the agent has a `read` wire to that vault (without the wire the engine refuses it as
     `workspace_vault_unwired`). Go through the INFO lines and do both for each private one,
     before or right after the deploy.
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
   - `scratch_not_reset`: this boot could not move the project's scratch
     (`/tmp/wheel-scratch/<base uid>`) aside, so it would carry over. Find why in the host log
     ("could not move a project scratch aside"), fix it, and restart the host. The next boot
     retries; the project stays refused until then. If the message says every start is refused,
     the scratch root itself could not be reset.
   - The host log line "could not remove old project scratch" for a `.reset-*` dir under `/tmp/wheel-scratch` means a
     holding dir from a scratch reset was not fully deleted. It is root's 0700, so no project can
     reach it and it only costs disk. The next boot tries again; delete it by hand if it stays.
   - `.remove-*` dirs (root's 0700) beside a project's data, run or scratch dir: a destroy or a new
     block's clear found a process of the block still alive and left the tree set aside. Stop
     that process, then delete the dir by hand.
   - The scratch root is now pinned to `/tmp/wheel-scratch`; the old host defaulted to
     `/var/lib/wheel/s`. The boot reset only covers the new root. On Railway the old one was
     container filesystem and is gone after the redeploy. On a host where it sat on a persistent
     volume, delete `/var/lib/wheel/s` by hand after the deploy.
4. **Rollback.** Redeploy the previous image. Projects whose start was refused were not changed,
   so the old host runs them as before. Projects that did migrate do NOT run on a pre-split host:
   their data dir is 0711 and their files belong to slot uids. Roll back only before any project
   has migrated, or restore those projects from the pre-deploy volume snapshot. **Take that
   snapshot before step 2.**
5. Migrated projects log a warning: before the split, every agent could read every other agent's
   credentials. Re-issue OAuth/API credentials in `creds/` and rotate vault values.

A refusal stops only the project it names. The other projects start; one board the split can't
place doesn't take every tenant down.
