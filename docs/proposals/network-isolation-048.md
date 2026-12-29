# 048 — deploy the §5b network segmentation (wheel-host into its own Railway project)

**Status:** proposal, not yet executed. Loop adversary in before anyone runs the runbook (PM's
instruction, and the right call independent of it — this touches live tenant data on a volume that
cannot be trivially restored).

**Owner:** API. **Gates:** `docs/proposals/agent-grid-engine.md` §4 names this, alongside 037, as the
explicit security gate before real hosted multi-tenant traffic. **Confirmed live** by PM
(`redteam/findings/048-s5b-network-isolation-not-deployed.md`): `postgres.railway.internal:5432` and
`wheel-api.railway.internal:8080` both accept TCP from the wheel-host container today.

## Why this needs a plan before it needs a command

Moving `wheel-host` to a new Railway project is not a settings change — it is a new service with a
new volume, and the OLD volume holds every tenant's real data (`host.db`'s sandbox table, and every
project's `/data/projects/<id>/…`: sqlite state, vault ciphertext, chest blobs, git workspaces,
per-project Rust toolchains). There is no Railway "move project" operation; the data has to be copied,
and until the copy is verified, the old volume is the only copy that exists. That makes this
hard-to-reverse in the sense the operating instructions mean it, independent of severity — get the
cutover order wrong and it is a real outage or real data loss, not a config typo to fix forward.

**I do not have Railway credentials in this sandbox** (`railway` CLI is not installed here, and the
`secrets` vault this project wires me to declares no keys — confirmed, not assumed, before writing
this). `infra/railway/apply-settings.sh` already documents its own prerequisite as "auth comes from
the Railway CLI's own session, so `railway login` is the only prerequisite" — i.e. this has always been
run by whoever is logged in locally, not by CI or an agent. So this doc is the runbook for whoever holds
that session (operator), not something I can execute end-to-end myself. What I *can* and did do:
prepare every config/script change the migration needs, so the runbook is "run these," not "figure out
what to run."

## Target topology (§5b, verbatim)

> `wheel-host` … **in its OWN Railway project** (separate private network from the API + Postgres —
> ADVERSARY finding 003) … Reached by the API over its Railway-issued HTTPS domain with
> `WHEEL_HOST_SECRET` bearer + TLS (private networking does not cross projects) … Agents inside
> sandboxes therefore cannot reach Postgres or API internals at all.

Two Railway projects instead of one:

| Project | Services | Reachability |
|---|---|---|
| `wheel` (existing, `c6049c66-…`) | `wheel-api` (2 replicas), `Postgres` | Private networking between these two, as today. No `wheel-host`. |
| `wheel-host` (new) | `wheel-host` (1 replica), its own volume | No private link to the `wheel` project. Reached from the API over a **public HTTPS domain, bearer-gated** — the only channel Railway offers across projects. |

This means `wheel-host` **will** have `RAILWAY_PUBLIC_DOMAIN` set, which is the opposite of today's
guard (`crates/wheel-engine/src/host/config.rs:118-128` refuses to boot with one, unless
`ALLOW_PUBLIC_DOMAIN=1`). That guard's comment ("the host must never be reachable from the internet")
described the *old* topology, where private-networking-only was the whole protection; under §5b's
actual target, bearer+TLS on a public domain is the protection, by design — that is what "reached over
its Railway-issued HTTPS domain" means. The escape hatch already exists for exactly this
(`ALLOW_PUBLIC_DOMAIN=1`); nothing in `wheel-host`'s own code needs to change for the target state,
but the comment is now misleading about *why* and should be corrected in the same commit that flips the
flag in production, so a future reader doesn't "fix" it back.

## What breaks and needs updating

1. **`infra/railway/settings.json`** — one `project`/`environment` pair today, shared by both
   services. Needs a per-service project so the two live in different Railway projects. Done in this
   branch (see diff): each service now carries its own `project`/`environment`, defaulting to the
   shared top-level value so nothing else has to change until the new project id exists.
2. **`WHEEL_HOST_URL`** (on `wheel-api`) — today presumably `http://wheel-host.railway.internal:7100`
   (private DNS, same project). Once `wheel-host` moves, that name will not resolve from the `wheel`
   project at all — this is the fix taking effect, not a bug. Must become
   `https://<wheel-host's-new-public-domain>` before cutover, or the API loses its host entirely.
3. **`infra/prune-probe-projects.railway.sh`** — reaches `wheel-host` via `railway ssh --service
   wheel-host` today, which only works because the operator's local Railway session can address a
   service by name within one linked project. Once `wheel-host` is a separate project, this script's
   `railway link` step needs to target the `wheel-host` project specifically for that half of the
   script (it already separately links for Postgres) — a `railway link -p wheel-host` before the
   `wheel-host` calls, not a code change to the reviewed prune script itself.
4. **A deploy check that asserts the isolation, not just sets it up once** (finding 048's own fix
   recommendation) — added in this branch: `infra/railway/verify-network-isolation.sh`. Run after
   cutover and periodically after: SSHes into `wheel-host` and asserts `postgres.railway.internal` and
   `wheel-api.railway.internal` do NOT resolve/connect. Non-zero exit if either does, so it is fit for
   a CI/cron check, not just a one-time manual assertion.

## The limiter blocker: the lockout is fixed; two hardening items remain open

**What the blocker was.** The host's `auth_limit` keyed failed-bearer attempts on the **TCP peer address** and, once a
peer was over budget, refused ALL its requests *before* comparing the bearer — including a correct one. Behind
Railway's edge proxy the peer for every internet caller AND for `wheel-api` is the same edge address, so the moment
the host got a public domain, anyone who learned it could burn the shared budget and lock `wheel-api` out of the host:
a platform-wide outage from one `curl` loop, no secret needed.

**What it means now** (adversary, #138): a limiter can only throttle guesses by refusing them *without evaluating
them*; once a correct bearer must always pass, every guess is evaluated and a right one returns 200 whatever the
budget. Availability and guess-bounding are incompatible at the limiter. So the limiter is a logging/alerting device,
and **the only real guess resistance is the secret's entropy.**

Status of each prerequisite, checked against the code on `origin/main` (e6dcce5) and `sdk/dev-reconciled` — the host
module is identical on both. The host now lives in `crates/wheel-engine/src/host/` (formerly the `wheel-host` crate).

1. **Always admit a correct bearer — DONE.** `require_bearer` (`host/mod.rs:239`) compares in constant time and
   returns before the limiter is consulted (`:260-261`). Tests: `a_correct_bearer_passes_even_from_an_address_that_is_over_its_budget`,
   `a_correct_bearer_is_never_throttled` (`crates/wheel-engine/tests/host_config_and_proxy.rs`). **This closes the
   lockout** — a burned budget can no longer refuse `wheel-api`'s correct bearer.
2. **Charge failures to the edge-observed client — DONE in code; Railway behaviour STILL UNVERIFIED.** `host/auth_limit.rs`
   keys on the forwarded client when the operator names a reverse proxy in `WHEEL_TRUSTED_PROXIES`. Defence in depth
   only. Whether Railway's edge appends or passes a client `X-Forwarded-For` through is unknown: before setting
   `WHEEL_TRUSTED_PROXIES`, run `curl -H 'X-Forwarded-For: 203.0.113.9' https://<domain>/host/v1/healthz` against a
   build that logs the header (checklist step A) and record the answer here.
3. **Bound the failure map — DONE.** `MAX_TRACKED = 10_000`, expired entries swept while full, overflow shares one
   bucket (`host/auth_limit.rs`). Test `the_map_stays_bounded_however_many_distinct_callers_fail` drives 10^5
   distinct keys; `past_the_cap_new_callers_share_one_bucket_and_known_ones_keep_their_own` covers the overflow.
4. **Enforce entropy under a public domain — DONE.** `PUBLIC_SECRET_MIN_LEN = 32` (`host/config.rs`): with
   `RAILWAY_PUBLIC_DOMAIN` set, a `WHEEL_HOST_SECRET` under 32 characters refuses to boot. (Keyed on the domain
   rather than on `ALLOW_PUBLIC_DOMAIN=1`; same effect, since a domain without that flag refuses to boot anyway.)
5. **Two accepted secrets (current + previous) — NOT DONE.** There is one secret. Rotation is still a synchronized
   redeploy of the host and every API replica, which in practice means it will not happen.
6. **Tighten the guard, not just the flag — NOT DONE.** There is no `WHEEL_HOST_EXPECTED_DOMAIN`. Under
   `ALLOW_PUBLIC_DOMAIN=1`, a second accidental `railway domain` will NOT stop the boot.
7. **Alert on the host's 401/429 rate — operational, not code, and live AT cutover.** The log line exists. Since the
   limiter is now only an alerting device, an internet-facing host with no alert on it has no guess-detection at all,
   so the alert is wired before the domain exists (checklist step 13), not after.

**Adversary's ruling (2026-12-29, review of 4847ca8):** 1-4 verified in code. **5 and 6 do not gate the migration.**
- **5 follows the migration, on one condition already in the runbook:** the cutover is itself a rotation — step 5
  mints a fresh secret and step 13 sets it on `wheel-api` — and that step is **mandatory**: the old secret, which lived
  for months on a network sandboxes could reach, must never be accepted on the public domain. Without two accepted
  secrets a post-compromise rotation is a coordinated redeploy with a short outage; acceptable for an incident, not
  made worse by the migration. Wanted soon after it all the same, because a leaked secret now works from anywhere.
- **6 is follow-up hygiene.** Once the host is public by design, a second accidental domain is the same host behind
  the same bearer and TLS; the guard's value was catching an accidental FIRST exposure, which `ALLOW_PUBLIC_DOMAIN=1`
  deliberately disables.
- **7 goes live at cutover** (above).

What bearer+TLS on a public domain does and does not buy: sandboxes lose the private route to Postgres and to
`wheel-api.railway.internal:8080` (which also matters for #136's trusted-proxy header). It does NOT stop a sandboxed
agent, which has internet egress, from reaching the host's public domain; one shared secret still guards every tenant.

## Migration checklist (operator; needs the Railway session — `railway login`, workspace "Morgan Metz's Projects")

Maintenance window: every tenant engine is down from step 3 to step 12. Announce first. Nothing below
deletes the old service or its volume; until step 15 the old volume is an untouched, complete copy.
Do NOT let the old `wheel-host` run again after cutover (two hosts would both start every tenant's
agents); rollback means re-pointing `WHEEL_HOST_URL`, not restarting it (see Rollback).

Prerequisite: limiter items 1-4 above are in the code the OLD host runs (they are on `origin/main`; confirm the
running deploy is at or after e6dcce5) and the new image builds. Items 5-6 do not gate (adversary's ruling above);
item 7's alert must exist before step 13.

**A. Prepare (no downtime)**
1. [ ] Record the baseline: `railway link -w "Morgan Metz's Projects" -p wheel -e production -s wheel-host`, then
   `railway ssh -s wheel-host 'df -h /data; ls /data/projects | wc -l'` and
   `railway ssh -s wheel-host 'curl -s -H "Authorization: Bearer $WHEEL_HOST_SECRET" localhost:${PORT:-7100}/host/v1/healthz'`
   (note `projects_running`). Have ≥ that much free disk locally.
2. [ ] Create the project: `railway init -n wheel-host -w "Morgan Metz's Projects"` (or dashboard → New Project → Empty).
   Note the new **project id**, **environment id** and (after step 4) **service id** — they go in
   `infra/railway/settings.json` under `wheel-host` as `"project"`, `"environment"`, `"serviceId"`.
3. [ ] In the new project add a service from GitHub `Morgandri1/wheel`, branch `main`, Dockerfile
   `docker/Dockerfile.host` (dashboard: New → GitHub Repo). **Cancel/skip its first deploy, or let it
   fail** — it must not start against an empty volume. Do not add a domain.
4. [ ] `railway link -p wheel-host -e production -s wheel-host` (link the NEW project; `-s` first, see README
   "Gotchas"), then `railway volume add -m /data`. Size ≥ the old volume's used space + headroom
   (old is 5 GB; measured 4.5 G used on 6 Sep — check step 1's `df`, don't trust the dashboard).
5. [ ] Set variables on the NEW service (`railway variables --set 'K=V' -s wheel-host`, never paste the
   secret into chat/git, and do not put it on a command line — it lands in shell history and argv; use the dashboard
   variable editor or stdin). Read the old values with `railway variables -s wheel-host --kv` while linked
   to the OLD project. Copy verbatim: `SANDBOX_BACKEND=process`, `WHEEL_DATA_DIR=/data`,
   `WHEEL_HARNESS_AUTH_OAUTH_PROJECTS`, `PORT=7100`, plus any others `--kv` shows.
   **New/changed:** `ALLOW_PUBLIC_DOMAIN=1` (must be set BEFORE any domain exists or the host refuses to
   boot); `WHEEL_HOST_SECRET` = a **fresh** `openssl rand -hex 32` — **mandatory, not optional**: this is the
   rotation adversary's ruling on limiter item 5 depends on. The old secret lived for months on a network
   sandboxes could reach and must never be accepted on the public domain, so do not carry it across; set the
   same new value on `wheel-api` in step 13.
   Also set `WHEEL_MIGRATION_KEY` (a fresh `openssl rand -hex 32`, used only by steps 9-10) on BOTH the old and
   the new `wheel-host` service, the same way — never argv. It decrypts the archive holding every tenant's
   `engine_secret` and `vault_key`, so it is unset again at the end of step 11, not left for step 15.
6. [ ] Park the new service so restoring data doesn't race a running host: in the dashboard, new service →
   Settings → Deploy: set **Custom Start Command** `sleep infinity` and clear the healthcheck path
   (a failing check fails the deploy), then deploy. Confirm `railway ssh -s wheel-host 'ps aux | head'` shows
   only `sleep`, and `df -h /data` shows the new empty volume.

**B. Cutover (downtime starts)**
7. [ ] Park the OLD host the same way: link the OLD project, `-s wheel-host`; dashboard → Settings → Deploy →
   Custom Start Command `sleep infinity`, clear healthcheck path, redeploy. Confirm no `wheel-host`
   process (`ps aux`) — this quiesces every engine and `host.db`, giving a consistent copy. (This is
   why we do not simply stop the service: `railway ssh` needs a running container to read the volume.)
8. [ ] Checksum on the old side: `railway ssh -s wheel-host 'tar --numeric-owner -czf - -C / data | sha256sum'`. Save it.
9. [ ] **Encrypt before it leaves the container.** The tarball holds every tenant's decrypted secrets (`host.db` stores
   `engine_secret` and `vault_key` as plaintext, beside the vault ciphertext). Generate a key locally and keep it out of
   the archive's path; the transfer is then, e.g. (key passed via the remote environment as step 5's
   `WHEEL_MIGRATION_KEY`, never argv):
   `railway ssh -s wheel-host 'tar --numeric-owner -czf - -C / data | openssl enc -aes-256-cbc -pbkdf2 -pass env:WHEEL_MIGRATION_KEY | base64 -w0' | tr -d '\r\n' | base64 -d > wheel-data.enc`
   (base64 because a tty in `railway ssh` corrupts raw binary; the prune script's `tr -d '\r'` is the same fix). Compare
   `sha256sum wheel-data.enc` with the same pipeline's hash computed remotely — must be equal; mismatch = stop.
10. [ ] Push it up and decrypt on the new volume: `base64 -w0 wheel-data.enc | railway ssh -s wheel-host 'base64 -d | openssl enc -d -aes-256-cbc -pbkdf2 -pass env:WHEEL_MIGRATION_KEY | tar --numeric-owner -xzpf - -C /'`.
    **Unverified that `railway ssh` forwards stdin — test with a 1 MB file to `/data/.probe` first.** If it does not, the
    fallback is a private bucket + short-lived presigned URL carrying the ENCRYPTED file only; the object is deleted in step 15.
11. [ ] Verify the RESTORE, not just the transfer, on BOTH sides (old volume before, new volume after) and compare:
    `find /data -xdev -printf '%p %U:%G %m %y %s\n' | LC_ALL=C sort | sha256sum` — covers ownership, mode, type and size of
    every path (the step 9 hash proves only the transfer). Then `PRAGMA integrity_check` on `host.db` and every project's
    `wheel.db`: parking by redeploy may SIGKILL after the drain window, so treat every sqlite file as crash-recovered (WAL
    recovery is safe because `-wal`/`-shm` travel with the tree). `find /data -type s` first: sockets are not archived
    (`/run/wheel` is not on the volume; engines recreate theirs). **Go/no-go for step 14, decided before starting:** every
    project reconciles to its step-1 state and `projects_running` equals step 1's value.
    **As soon as this verification passes, unset `WHEEL_MIGRATION_KEY` on BOTH services** (adversary): otherwise the
    new host runs tenant workloads through the whole soak with the key to every tenant's secrets in its environment.
    Agents get an `env_clear`'d environment, so this is not an open hole — it is not left lying around either.
12. [ ] Unpark the new host: clear the Custom Start Command, restore the healthcheck (`./infra/railway/apply-settings.sh`
    after filling `settings.json` — its `wheel-host` entry now needs the new `project`/`environment`/`serviceId`),
    redeploy. `railway logs -s wheel-host` should show reconcile restoring the projects; wait for
    `projects_running` = step 1's value (project routes answer 503 `starting` until then — README "Gotchas").
13. [ ] **First, confirm the alert on the host's 401/429 rate is live** (limiter item 7 — the only guess-detection a
    public host has). Do not add the domain until it is.
    Then give it its address and repoint the API: `railway domain -s wheel-host` (with the NEW project linked and
    `-s` first — README warns `railway domain` acts on whatever is linked), target port 7100. Then, linked to the
    `wheel` project: `railway variables --set 'WHEEL_HOST_URL=https://<new-domain>' --set 'WHEEL_HOST_SECRET=<new secret>' -s wheel-api`.
    The API reads `WHEEL_HOST_URL` once at boot (`config.rs`), so this redeploys both replicas — watch
    `railway deployment list -s wheel-api` reach SUCCESS.

**C. Verify (downtime ends)**
14. [ ] `curl -s https://<new-domain>/healthz` → 200; `curl -s -o /dev/null -w '%{http_code}' https://<new-domain>/host/v1/healthz` → **401**
    (bearer enforced on the public route). Through the public API: sign in, open an existing project,
    confirm its board loads and an agent responds; create a throwaway project and delete it.
    Then `railway link -p wheel-host -s wheel-host && ./infra/railway/verify-network-isolation.sh` → exit 0. **This is the acceptance test for 048.** It exits 0 (isolated, every probe ran), 1 (reachable — 048 open) or 2 (could not
    measure — never reported as isolated); it probes as root AND as a sandbox uid, with a public-name positive control, and is
    itself tested against a stub `railway` (`infra/tests/verify-network-isolation.test.sh`).
15. [ ] Leave the OLD service parked (`sleep infinity`) and its volume alone for a soak period (your call, days not
    hours). **Then, as a step not a suggestion: delete `wheel-data.enc` from the laptop, any bucket object, and the
    local copy of `WHEEL_MIGRATION_KEY`** (it is already off both services since step 11).
    Only then delete the old service + volume. Update
    `infra/prune-probe-projects.railway.sh` (its TODO) and README topology text in the same PR that fills in `settings.json`.

**Rollback (any point before step 15's deletion):** link `wheel`, `railway variables --set 'WHEEL_HOST_URL=http://wheel-host.railway.internal:7100' --set 'WHEEL_HOST_SECRET=<old secret>' -s wheel-api`;
park/stop the NEW service first, then un-park the OLD (clear start command, restore healthcheck, redeploy).
Data written on the new host after cutover is not on the old volume — decide before rolling back after real traffic.

## What does NOT change

- `wheel-api` stays where it is, with Postgres, exactly as §5b already specifies for that pair.
- The host's own code (`crates/wheel-engine/src/host/`, formerly the `wheel-host` crate) needs no
  changes for this — `ALLOW_PUBLIC_DOMAIN=1` is an existing, already-tested escape hatch
  (`crates/wheel-engine/tests/host_config_and_proxy.rs`), not new surface. The guard's doc comment
  has been tightened alongside this plan to state the target reasoning rather than the old one.
- `WHEEL_HOST_SECRET` stays the single bearer between the two projects — nothing here changes what
  authenticates the API↔host hop, only which network it travels over.

## Open questions for review (adversary + PM)

1. Bearer+TLS on a public domain — **answered (adversary, 2026-12-29):** acceptable. The lockout lever is closed
   (limiter items 1-4), a 32-character secret is enforced, items 5-6 follow the migration on the conditions in the
   limiter section (the cutover's secret rotation is mandatory; the 401/429 alert is live before the domain
   exists), and an IP allowlist is not available on Railway's edge.
2. The checklist above is a real maintenance window (every tenant engine down during the volume copy).
   Confirm that's acceptable, or whether a live-migration approach (stand up the new host, replicate
   ongoing writes, cut over with a much shorter freeze) is worth the extra complexity for this one
   move. I think the simple stop-copy-start version is right for a one-time migration of the current
   data size (single-digit GB), but this is exactly the kind of judgement call that should not be made
   unilaterally.
3. Confirm who actually runs the runbook — this doc assumes "whoever holds the Railway session," which
   today is the operator. If that's meant to become an agent's job going forward, that agent needs a
   scoped Railway credential handed to it deliberately (the credential-distribution rule in
   ARCHITECTURE.md is written for a different credential class, but the spirit — no change to a
   dangerous distribution path without review recorded in `redteam/reviews/` — applies here too).
