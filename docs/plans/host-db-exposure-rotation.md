# Runbook: rotating project secrets after a host.db exposure (finding 066)

**Status:** runbook for future multi-tenant deployments; **not run for the 2026-12-29 incident.** The Railway deployment ran
exactly one project when the exposure was found, and that project's own agents could already read the same values from the
engine's environ (P1, closed by V1), so nothing crossed tenants and Morgan cancelled the rotation. **Do not run this for that incident.** One caveat (adversary):
`/data/projects` also holds a stopped second project dir (`84fb2214-…`, 0700); if `host.db` has a row for it, "single-project"
needs Morgan's confirmation. The vault-key rotation code
below is backlogged as a follow-up task, not built. The file-mode hotfix ships regardless. **Owner:** sdk (plan); api (API
tooling); sdk-runtime (host/engine).

## What was exposed

`/data/host.db`, `-wal` and `-shm` on the production wheel-host were `0644 root`, and `/data` was `0755`. Every agent of every
project runs as a non-root uid on that host and could read them. That was confirmed by permission checks only (`test -r` as uid
21088), never by opening the file. The `projects` table holds every project's `engine_secret` and `vault_key` in plaintext. The WAL
also holds earlier row versions.

What each stolen value is worth on its own:

| Secret | Use without a second boundary | Second boundary still required |
|---|---|---|
| `engine_secret` (of project B, read by a tenant of A) | none | reaching B's engine control plane: a unix socket in B's 0700 run dir, or the host proxy, which needs `WHEEL_HOST_SECRET` (not in `host.db`) |
| `vault_key` (of B) | none | B's vault ciphertext, in B's `wheel.db` inside B's 0700 project dir. **For anyone holding a volume snapshot or backup of `/data` there is no second boundary:** that one copy holds `host.db` and every `wheel.db`, so the boundary is operator access to backups, not a tenant uid |
| own project's values | same as P1 in `docs/plans/sandbox-drivers.md` | none: already reachable via `/proc/<engine>/environ` until V1 ships, and the agent can read its own `wheel.db` directly (same uid). After the chmod and V1 the key is out of reach, but any vault value already read stays read (decision 3) |

So this is one boundary from full cross-tenant compromise, not a compromise by itself. The keys still have to be treated as
disclosed: we can't prove nobody read them, and copies of the ciphertext (backups, snapshots) outlive the 0700 dirs.

## Order of operations (against the running host)

Rotating before the exposure is closed is wasted work, so:

1. **Close the exposure.** Morgan's chmod (600 on the three files, 711 on `/data`), then the code hotfix (`host.db` created and
   re-chmodded 0600 at every open; `/data` 0711; boot refuses group/other bits). Verify from an agent: `test -r /data/host.db` fails.
2. **Ship V1** (engine non-dumpable). Until it ships, any agent can re-read its *own* project's fresh secrets from
   `/proc/<engine>/environ`, so rotating the own-project values before V1 is also wasted. Cross-project values are already safe after step 1.
3. **Rotate `engine_secret`, per project**, with the existing, tested tool (`wheel-api` example `rotate-engine-secret`, runbook
   `docs/runbooks/rotate-engine-secret.md`):
   - a dry run first: it decrypts the current row and refuses if `API_MASTER_KEY` can't;
   - then `--apply`;
   - then **restart the project**. `restart` calls `reprovision`, which re-sends the secret to the host and respawns the engine
     with it in one step, so the host never presents a bearer the engine doesn't hold.
   - Cost: one engine restart per project, so every agent in it restarts and resumes its session.
4. **Rotate `vault_key`, per project.** This needs new code (below) and is the only step that touches tenant data.
5. **Afterwards:**
   - old WAL frames and any backup or snapshot of `host.db` from before step 1 still hold the OLD values; they're dead after steps 3–4;
   - record the rotation (project id, time, operator) in reports. Never record the values.

Steps 3 and 4 can be done per project, at that project's quiet time, and in either order. Combining them makes it one restart per project instead of two.

## Vault-key rotation: what has to be built

Today it is not possible. Vault values are AES-256-GCM, one key per project (`wheel-kernel/src/vault.rs`), and their AAD binds node and key.
There's no key id. `rotate-engine-secret` explicitly refuses to touch `vault_key_enc`. Proposal (sdk-core: kernel vault; sdk-runtime:
host/engine; api: API tool):

- **API (api):** a `rotate-vault-key` example modelled on the engine one. It decrypts the current `vault_key_enc` first and refuses
  otherwise. It generates a new key and stores **both**: `vault_key_enc` = new, and `vault_key_prev_enc` = old, in a new column. It
  prints nothing. `reprovision` sends both to the host.
- **Host (sdk-runtime):** `PUT /host/v1/projects/:id` accepts an optional `vault_key_previous`; it's stored in `host.db` (0600 by
  then) and passed to the engine alongside `WHEEL_VAULT_KEY`, by env today and by the E1 pipe once that lands.
- **Engine (sdk-core + sdk-runtime):** at boot, if a previous key is present, **re-key in one SQLite transaction before serving
  anything**: decrypt every `vault_values` row with the previous key (same AAD), re-encrypt with the new key and a fresh nonce, then
  commit.
  - Any row that fails to decrypt aborts the whole transaction. The engine then refuses to start with a named reason; it never
    serves a half-rotated vault. A row that already decrypts with the NEW key counts as done, so a crash mid-boot just retries.
  - After commit, the engine reports `rekeyed: n rows` on its bearer-gated status route.
- **API, completing the rotation:** once the engine reports success, an explicit `--finish` step deletes `vault_key_prev_enc`. The
  host drops its copy on the next `PUT`.
- **Tests:**
  - round trip: values written under the old key read back under the new one;
  - one corrupted row → nothing is re-keyed, and the engine refuses to start;
  - restart mid-rotation is idempotent;
  - the old key alone no longer decrypts anything after `--finish`;
  - neither key appears in logs, argv or `/v1/board`.

Rotating the vault key does **not** rotate the vault's *contents* (the API keys and tokens users stored). If a tenant's own vault
values were reachable (P1 before V1, or a backup copy), the owner must rotate those at their providers. That is Morgan's call to
communicate, and it can't be done on our side.

## Decisions for Morgan

1. Rotate `engine_secret` for every project after steps 1–2? This is recommended: the tool exists, and it costs one restart per project.
2. Build and run vault-key rotation (about a day of work across api, sdk-core and sdk-runtime, with adversary review)? Recommended,
   because backups and snapshots of `wheel.db` + `host.db` would otherwise stay decryptable forever.
3. Tell project owners to rotate the provider credentials they stored in vaults? This depends on whether we treat their vault
   contents as read (see the table above).
