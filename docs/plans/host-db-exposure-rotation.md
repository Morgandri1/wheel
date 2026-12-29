# Secret rotation after a host.db exposure (finding 066)

**Status:** not needed for the 2026-12-29 incident; kept for future multi-tenant deployments.

The production wheel-host ran exactly one project when `/data/host.db` was found world-readable, and that project's own agents could
already read the same `engine_secret` and `vault_key` from the engine's environ (P1 in `docs/plans/sandbox-drivers.md`, closed by V1).
There was no cross-tenant exposure, so Morgan cancelled the rotation. The file-mode hotfix still ships.

If this happens on a multi-tenant host, the order is:
1. close the exposure (file modes) and ship V1;
2. rotate each project's `engine_secret` with the existing `rotate-engine-secret` tool and restart the project
   (`docs/runbooks/rotate-engine-secret.md`);
3. rotate each `vault_key`. That needs code that doesn't exist yet: the API stores the new and previous keys, the host passes both,
   and the engine re-keys every `vault_values` row in one transaction at boot, refusing to start on any failure. A `--finish` step
   then drops the previous key.

Rotating the vault key doesn't rotate what users stored in their vaults. Owners must rotate those credentials at their providers.
