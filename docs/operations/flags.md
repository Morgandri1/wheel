# Feature flags: operator runbook

Design: [`docs/plans/releases-and-flags.md`](../plans/releases-and-flags.md).

Flags turn a risky change off without a rebuild. They are never security controls.

## The kill switch

`WHEEL_FLAGS` is a comma-separated list of `+name` and `-name`, for example
`WHEEL_FLAGS=-tool_mcp_exposure`. A flag named there is locked: no setting saved in the UI changes it.

A process refuses to start on a malformed, repeated or unknown name, and says which in one line.
A name of a flag that has since been removed is accepted, warned about and ignored.

### Railway

1. Set `WHEEL_FLAGS` on **wheel-host** and on **wheel-api**, to the same value.
2. Restart both services.

Expect the host to be unavailable while it restarts. Its project routes answer 503 until it has
restored the projects that were running, and agents' turns are drained first.

### VPS (`wheeld`)

1. Set `WHEEL_FLAGS` in `/etc/wheel/wheeld.local.env`. (`wheeld.env` beside it belongs to
   `install.sh`.)
2. `systemctl restart wheeld`

Expect every board to be unavailable until the daemon is back.

### Verify

`GET /v1/engine` on a project lists `flags`, the set that engine is **running**. The host also logs
one line per engine start, `resolved feature flags`, with the set and any warnings.

## Settings saved through the UI

The host keeps what the API sends it and applies it at each engine's next start. "Apply now"
restarts the affected engines one at a time, each draining first.

With the Docker backend, a **start** of a project whose engine is already running also restarts it
(draining first) if a saved setting has changed what it should run. A setting a build does not know is
kept and ignored.

## Before a manual downgrade

**Edit `WHEEL_FLAGS` first.** Remove every flag the older release does not have; it will not start
while one is named.

An automatic update that `wheeld` rolls back needs nothing: the restored build ignores the names
it does not have and keeps the rest, your kill switches included, until you change the value. It
logs an error naming what it ignored. Fix the file when convenient.
