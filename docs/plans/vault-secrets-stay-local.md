# Task 31: vault wires are `read` or `inject`

Owner of this plan: sdk. Status: draft for adversary review. Base: `main` 9da695c.

This replaces the earlier broker/proxy plan (f7c566a and its amendments), which PM withdrew on 2026-12-29 after
Morgan rescoped the task.

## 1. Goal

Morgan: "agents shouldn't be able to directly access secrets, like with an echo or something similar. When a vault
is wired to an agent, the wire should be set to read if that agent can read anything from source, and if it's set to
inject, the user picks which environment variables get injected into that process' individual environment."

And on the env caveat: "Anything accessible in an agent's env is presumably compromised anyway."

So:
- The goal is **least privilege per wire**.
- It is not secrecy from the AI provider. Anything in an agent's environment is readable by the agent, through
  `echo` or `/proc/self/environ`, and so by its provider. The UI says so plainly.
- Dropped: the provider proxy, the git proxy, the outbound filter, per-harness scrubbers, the Codex capture run and
  the dependency on task 26 V1–V3.

## 2. Model

An agent → vault or script → vault `read` wire gains a **mode**:

| Mode | `wheel secret get` / MCP `secret_get` | Env at spawn |
|---|---|---|
| `read` (default; today) | allowed for every key of the vault | every key, under its own name (today) |
| `inject` | refused: exit 3, "vault <v> is wired as inject: its values are given only as environment variables" | only the selected keys, each under its own name or a chosen env var name |

- Schema: `Wire` gains `inject: Option<Vec<InjectKey>>`, where `InjectKey = { key, env?: String }`.
  - `None` means `read` mode.
  - `Some(list)` means `inject` mode. An empty list is valid and injects nothing.
  - It is valid only on agent/script → vault `read` wires and is rejected anywhere else, with a named reason, on
    create, update and apply.
- **Env var names.** A chosen name must match `^[A-Z_][A-Z0-9_]*$`. It may not be one the engine sets or that
  changes how a process loads code:
  - `PATH`, `HOME`, `USER`, `SHELL`, `TMPDIR`;
  - anything starting with `WHEEL_`, `LD_`, `DYLD_`, `NODE_` (except `NODE_EXTRA_CA_CERTS`), or `PYTHON`;
  - `BASH_ENV` and `ENV`.

  A refused name gets a named reason.
- **One name, one source.** Two wires that would put the same env var name into one node are refused at wire
  create/update, with a 409 naming both vaults and the name. A node that reaches such a state another way (a vault
  key added later) refuses to start with that reason. This extends today's ambiguity rule for credential keys, which
  now applies to the *effective* env name: a key injected as `CLAUDE_CODE_OAUTH_TOKEN` counts as that credential.
- **Missing keys.** A selected key the vault does not hold is skipped at spawn. The inspector marks it "not in the
  vault". The spawn does not fail.
- **Harness credentials.** Auth detection (`GET auth` → `mode:"env"`), the fallback vault and the ambiguity rule look
  at the effective env names a node will receive from both modes, not at raw vault keys over `read` wires.
- **Scripts.** Same rules. A script on an `inject` wire gets the selected keys in its process env, and `wheel secret
  get` is refused with its own token.

## 3. Kept from the earlier plan (cheap, and they matter)

- Vault values stay off `/v1/board`, logs and transcripts (exact-match redaction, as today).
- Error strings name keys, never values.
- The agent inspector lists which env vars come from which vault and key, and the mode of each vault wire.

## 4. Migration and changes

- Existing wires stay `read` (`inject` absent), so nothing changes on upgrade. New wires default to `read`, which
  matches today.
- The mode and key list are set through the normal wire create/update route on the control plane, and by board
  apply and `wheel.toml` import, which carry the field.
  - Agents cannot change it: no CLI or MCP route sets it, and a `wheel grant` creates a `read`-mode wire only from a
    `read`-mode wire.
  - Granting from an `inject` wire creates an `inject` wire with the same keys, never wider.

## 5. UI (web)

The wire inspector has a mode switch, with plain wording:
- **Read**: "this agent can read every value in this vault (`wheel secret get`), and all of them are in its
  environment".
- **Inject**: "only the selected values are put in this agent's environment. It cannot fetch others. Anything in
  its environment can be read by the agent and its AI provider."

Inject mode has a key picker with an optional env var name per key, and validation messages from the engine. The
agent inspector shows each injected env var with its vault and key.

## 6. Tests (QA updates the VAULT-* IDs)

1. An `inject` wire puts exactly the selected keys, under the chosen names, into the child env. Nothing else from
   that vault is present. A `read` wire behaves as today.
2. `wheel secret get` and MCP `secret_get` on an `inject` wire give exit 3 with the named reason. A `read` wire
   works.
3. Validation: `inject` on a non-vault wire is refused. A refused or invalid env name is refused. Two wires mapping
   one env name into a node give 409. A later key collision refuses the start.
4. Auth detection: a key injected as `CLAUDE_CODE_OAUTH_TOKEN` counts as authentication. A collision between it
   and another vault's credential is refused.
5. Migration: existing wires come out `read`. Export, import and apply round-trip the field.
6. Grant: from an `inject` wire, the result is never wider than the grantor's.
7. A script on an `inject` wire gets only the selected keys, and `secret get` is refused.
8. Redaction: a value from either mode never appears on `/v1/board`, in logs or in transcripts.

## 7. Milestones and owners

| M | Work | Owner |
|---|---|---|
| I1 | Schema (`Wire.inject`, validation, env-name rules), migration, kernel env selection, effective-name ambiguity and auth detection, grant rule | sdk-core |
| I2 | Spawn env (agents, scripts, builder), `secret get` / MCP refusal, control-plane route | sdk-runtime (builder: sdk-extensions) |
| I3 | Wire inspector mode switch and key picker, agent inspector env list | web |
| I4 | Apply/import carry the field; nothing else unless review finds something | api |

No flags: `read` is today's behaviour and `inject` is opt-in per wire.
