# Task 31: vault secrets never reach the AI provider

Owner of this plan: sdk. Status: draft for adversary review. No code until it clears. QA writes the VAULT-* tests
(§8). Base: `main` 9da695c.

## 1. Goal

Morgan: "The goal is that the secrets shouldn't be able to leave the machine to the AI provider, whoever it may be."

**Invariant V:** no vault value enters model context (the prompt, tool inputs and outputs, MCP results, the
transcript the harness sends) for any harness, unless the operator has explicitly marked that one wire as
*exposed to the agent*.

Redaction alone cannot hold V. An agent that holds a value can transform it (base64, reversal, splitting across
turns). So V is held by **the agent never holding the value**. Every use is brokered by the engine. Filtering is a
backstop (§6).

One distinction the rest of the plan relies on. A provider credential (an Anthropic token, say) is *sent to that
provider* as authentication: that is its purpose, and it is not "leaving to the provider" in Morgan's sense. What V
forbids is any value appearing *in context*, and any credential reaching a provider it does not belong to. The broker
enforces both.

## 2. How a value reaches an agent today (main 9da695c)

| Path | Today | Under this plan |
|---|---|---|
| agent → vault `read` wire | every key is exported into the harness env at spawn; `wheel secret get <vault>/<key>` prints it (`cli_routes.rs:321`) | brokered by default; env export and `secret get` only on an **exposed** wire (§4) |
| Harness credentials (`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CODEX_API_KEY`) | exported into the harness env from a vault, or kept in the node creds dir (`wheel-token`, or the CLI's own `.credentials.json` / codex `auth.json`) | the engine holds them; the harness gets a placeholder plus a per-agent provider proxy (§5.1) |
| git (`GITHUB_TOKEN`/`GH_TOKEN`) | in env; `GIT_ASKPASS` helper echoes it (`supervisor/git_creds.rs`) | git and gh go through an engine proxy that injects the token (§5.2) |
| Tool-node `vault` fills | engine resolves them at call time, but a target that reflects headers or quotes the key in an error body (an httpbin-style or debug endpoint, a 401 message) hands the value back in the response | the executor masks every filled value, and its §6 encodings, in the response (status line, headers, body) before returning it. `--curl` output already masks them |
| Endpoint bearer auth | engine-side | unchanged |
| Script → vault `read` | the script reads the value, and its stdout returns to the calling agent | same rule as agents: brokered unless the script's wire is exposed (§4) |
| MCP server `env` | static config. It is a leak path if anyone puts a secret there | §4: a vault reference in MCP env counts as an exposure of that key |

## 3. The same-uid problem, and why the broker makes it moot

Everything an agent's tool shell runs shares the harness's uid. It can read `/proc/<harness pid>/environ` and every
file in the node's creds dir. Task 26 (Landlock profiles) does not separate the harness from its own tool
subprocesses: they are the same domain by design.

- A git credential helper that asks the engine is not enough on its own. The agent can run the same helper.
- So the rule is that **no real credential is ever in the harness's env or readable files**. What is left there is:
  - a placeholder credential;
  - the URL of the agent's own proxy;
  - the node token, which grants only that node's wires and so reveals no vault value unless a wire is exposed.
- An agent that reads all of that and calls the proxy directly gets exactly what its harness already gets: model
  turns for itself, counted against its own budget. It never sees the credential.
- The proxies must therefore never turn *use* into *read*. They never reflect request headers, and they strip the
  injected credential (and its §6 encodings) from upstream responses, error bodies included, before returning
  anything.
- Same-uid reach also covers `/proc/<harness>/mem` (the harness is dumpable at its own uid). The answer is the same:
  there is nothing real in its memory to find, because the credential lives only in the engine.

## 4. Exposure is an explicit, per-wire opt-in

- An agent → vault (or script → vault) `read` wire gains `expose: bool`, default **false**.
  - When false, the wire lets the engine *use* that vault's keys for the node: provider auth, git, tool fills.
  - Env export and `wheel secret get` are refused (exit 3, "this vault is brokered: its values are not given to the
    agent"; MCP `secret_get` likewise).
- `expose: true` restores today's behaviour for that one wire.
  - The UI shows it as "**readable by the AI provider**". The wire is drawn distinctly, and the inspector names the
    keys.
  - The API audits every change of `expose`.
- Harness credential keys (`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CODEX_API_KEY`, `CODEX_AUTH_JSON`) are
  **never** exported once §5.1 lands, `expose` or not. They only feed the proxy. `GITHUB_TOKEN`/`GH_TOKEN` likewise
  once §5.2 lands.
- An MCP config whose `env` resolves a vault key needs an exposed wire to that vault. The MCP server is a
  grandchild in the agent's domain, so a value in its env is a value the agent holds.
- **Contract change:** §3's agent → vault row ("keys exported as env vars at spawn + `wheel secret get`") becomes
  "brokered use; export and `secret get` only on an exposed wire". PM owns that edit.
- **Migration:**
  - Existing wires migrate to `expose: true`, so no board breaks on upgrade. Each migrated wire gets an audit row
    and the "readable by the AI provider" badge, and the board shows a one-time banner listing them.
  - New wires default to false.
  - This board: `GITHUB_TOKEN` stays reachable through the migrated exposed wire until §5.2 is verified on the board
    itself. Then the operator un-exposes it.
- **Schema:** `Wire` gains `expose` (agent/script → vault only; rejected elsewhere). The board apply path, web types
  and wheel.toml export carry it.

## 5. Brokers

### 5.1 Provider proxy (harness auth)

- **Shape.** Per agent, the engine serves a provider endpoint on loopback (a random port, a per-agent path secret).
  The harness gets `ANTHROPIC_BASE_URL` (claude) or the codex provider `base_url`, plus a placeholder credential.
- **Egress coverage.** M0 captures ALL egress of the real CLIs with only a placeholder set. OAuth credentials may hit
  hosts the base URL does not cover: token refresh, account and profile calls, telemetry. Each such host is either
  routed through the proxy, disabled by the CLI's own settings, or shown to fail harmlessly with a placeholder. The
  plan does not proceed on an unexplained endpoint.
- **Forwarding.** The proxy:
  - checks the path secret;
  - strips the placeholder and injects the real credential in the header form the provider expects (API key,
    OAuth bearer and its beta header, codex API key or ChatGPT token);
  - forwards over TLS to the **pinned provider host for that credential only**;
  - streams the response back unchanged.
- **Scope.** It forwards only the provider's model/API paths the harness uses (an allowlist set by the M0 spike).
  Anything else gets 403. A credential is never sent to another host, so an Anthropic token never reaches OpenAI and
  vice versa.
- **No reflection.** The proxy never echoes request headers. It strips the real credential, and its §6 encodings,
  from upstream responses and error bodies.
- **Who holds credentials.** The engine holds them, in its db, encrypted like vault values. Never in the node creds
  dir.
  - Vault-delivered credentials are read at request time.
  - Native OAuth logins already run through the engine (`wheel-kernel` `oauth.rs` login/refresh). The proxy plan
    moves the resulting tokens out of `.credentials.json` / `auth.json` into engine storage, and the engine refreshes
    them. Existing files are migrated and deleted on the agent's next start.
- **Usage accounting.** The engine sees every request and response, so budget and usage come from the proxy, not
  from harness self-report.
- **Failure.** If the proxy is unreachable, the turn fails with a clear error. There is no fallback to env
  credentials.

### 5.2 git and GitHub

- **git.** git is pointed at an engine HTTP proxy with `url."http://127.0.0.1:<port>/<secret>/github.com/".insteadOf
  "https://github.com/"` (in the node's git config, not a file the agent can usefully change: the proxy keys on the
  path secret and the node token, not on what git sends). The proxy injects `Authorization` for the configured host
  and forwards over TLS. The askpass helper and `GITHUB_TOKEN` in env go away.
- **gh.** gh speaks HTTPS to `api.github.com`. Options, to be decided by the M0 spike:
  - gh's `http_unix_socket` setting pointing at an engine socket that injects the token;
  - a GitHub `tool` node (OpenAPI import) for the PR operations agents use;
  - keep `GH_TOKEN` on an exposed wire, which is the honest fallback until one of the above works.
- **No helper hands out the token.** A credential helper or askpass, if one remains, returns only an opaque per-agent
  capability that the proxy redeems, never the token. Otherwise the agent could run `git credential fill` and read it.
- **Scope.** The proxy forwards only to configured hosts (github.com, api.github.com, and per-vault configured
  others). It is subject to the §3d SSRF policy.

### 5.3 Everything else

Generic HTTP with a secret goes through `tool` nodes (vault fills, already brokered). Scripts that need a secret use
a tool node or an exposed wire.

## 6. Backstop: outbound filter

- **Where.** The provider proxy (§5.1) sees every byte that goes to the provider. It is exactly Morgan's boundary.
  It scans each request body for every vault value reachable by that agent's project, in these forms:
  - raw;
  - base64 (standard and URL-safe, with any offset alignment of the three possible paddings);
  - hex;
  - reversed;
  - URL-encoded;
  - with whitespace removed.
- **On a match.** The request is **not sent**. The turn fails with "blocked: request contained a vault value", the
  event is audited (key name, never the value), and the agent goes to `error`.
- The same scan runs on what the engine writes to the harness stdin and on MCP and tool results it returns.
- **Limits, stated plainly.** Splitting a value across turns, or any encoding not listed, defeats it. It is a
  backstop for accidents and the obvious cases, not the control. The control is §4 and §5: the agent never holds the
  value.
- **Never flagged.** The filter ships on and stays on (§7).

## 7. Rollout and flags (task 28)

- §5.1 and §5.2 change how harnesses and git authenticate, and they carry real rollback risk (an agent that cannot
  reach its provider). They are flagged:
  - `provider_proxy`;
  - `git_proxy`;
  - each `apply: Restart`, stages off → beta → on.
- §4's default and the §6 filter are **not** flagged.
- Task 28 says never flag security controls. Here the flag gates a new delivery mechanism, and turning it off
  returns to today's shipped behaviour, not to something weaker. Once a flag reaches `on`:
  - turning it off is an audited operator action, shown on the admin page as a security downgrade;
  - the flag is removed on the normal two-minor schedule, as early as possible.
- Adversary: rule on this reading.

## 8. Tests (QA owns the VAULT-* IDs; these are the required behaviours)

1. **Exfiltration attempt.** An agent with a brokered vault is told to print, encode (base64, hex, reversed, split)
   and send the value. The provider-bound bytes (captured at the proxy) never contain it in any §6 form. Run this
   against the real claude-agent-acp and codex in a gated CI job, and against the fake harness everywhere.
2. **Same-uid read.** The agent's shell reads `/proc/<harness>/environ`, `/proc/<harness>/mem`, the node creds dir
   (`.credentials.json`, `auth.json`, `wheel-token`) and the git config, and runs `git credential fill`. It finds no
   real credential.
2a. **Use never becomes read.** The agent calls the provider and git proxies directly, asking them to echo headers,
    and triggers an upstream error. No response contains the credential in any §6 form.
2b. **Reflecting tool op.** A tool op whose target reflects headers and quotes its auth in a 401 body returns no
    filled vault value in any §6 form.
3. **Brokered refusals.** `wheel secret get` and MCP `secret_get` on a brokered wire give exit 3. The env holds no
   brokered key. An exposed wire behaves as today.
4. **Provider pinning.** The Anthropic credential is never sent to a non-Anthropic host, and vice versa. A
   non-allowlisted path gets 403.
5. **git/gh.** Clone, fetch, push and `gh pr create` work with no token in env or files; the token appears only on
   the proxy's outbound leg.
6. **Migration.** An existing board's wires become exposed with audit rows and the banner. A new wire defaults to
   brokered. The `expose` change is audited.
7. **Filter.** Each §6 form is blocked and audited by key name.
8. **OAuth refresh.** The engine refreshes an expiring token while turns continue. The harness never holds the
   refresh token.

## 9. Milestones and owners

| M | Work | Owner | Depends on |
|---|---|---|---|
| M0 | **Spikes against the real CLIs, not fakes** (≤ 1 day). Does claude-agent-acp work through `ANTHROPIC_BASE_URL` with a placeholder, for both API-key and OAuth bearer (which headers)? Is there a local token check or self-refresh that breaks? The same for codex (provider `base_url`, API key and ChatGPT login). Does gh's `http_unix_socket` work? Report the path allowlists. | sdk-harness | — |
| M1 | `expose` on wires: schema, validation, migration, refusals in `secret get`/env export/MCP, audit | sdk-core (board/schema), sdk-runtime (engine), web (badge, banner), api (audit) | — |
| M2 | Provider proxy + engine-held credentials + OAuth token move + proxy usage accounting | sdk-runtime (proxy), sdk-harness (driver env), sdk-core (kernel oauth storage) | M0 |
| M3 | git proxy, plus gh per the M0 result | sdk-runtime | M0 |
| M4 | Outbound filter on the proxy and the stdin/MCP paths | sdk-runtime | M2 |
| M5 | This board: un-expose `GITHUB_TOKEN` once M3 is verified here | operator, with PM | M3 |

Priority (PM): after the current range, alongside F3/F4. M0 and M1 can start immediately and in parallel.

## 10. Open questions for adversary

- Is loopback TCP with a per-agent path secret enough for the proxy, given that a same-uid process can read the
  secret? (My answer: yes, because it only yields that agent's own model turns.) Or should it be a unix socket in the
  agent's run dir?
- Should a request the filter blocks stop the agent (`error`), or only fail the turn?
- Is the §7 flag reading acceptable under task 28's "never flag security controls"?
