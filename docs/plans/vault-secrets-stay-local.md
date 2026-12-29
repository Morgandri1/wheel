# Task 31: vault secrets never reach the AI provider

Owner of this plan: sdk. Status: adversary cleared M0 and M1 on 5c1c47e. R1–R5 from that review are folded in below and
must be cleared before M2–M4. No M2–M4 code until then. QA writes the VAULT-* tests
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
| Script → vault `read` | the script reads the value, and its stdout returns to the calling agent | same rule as agents: brokered unless the script's wire is exposed (§4). A script's exposure does not pass to its caller: the result is masked (§4) |
| MCP server `env` | static config. It is a leak path if anyone puts a secret there | §4: a vault reference in MCP env counts as an exposure of that key |

## 3. The same-uid problem, and why the broker makes it moot

Everything an agent's tool shell runs shares the harness's uid. It can read `/proc/<harness pid>/environ` and every
file in the node's creds dir. Task 26 (Landlock profiles) does not separate the harness from its own tool
subprocesses: they are the same domain by design.

- A git credential helper that asks the engine is not enough on its own. The agent can run the same helper.
- So the rule is that **no real credential is ever in the harness's env or readable files**. What is left there is:
  - a placeholder credential, which is a per-agent token for its own proxies only (§5.1);
  - the URL of the agent's own proxy;
  - the node token, which grants only that node's wires and so reveals no vault value unless a wire is exposed.
- An agent that reads all of that and calls the proxy directly gets exactly what its harness already gets: model
  turns for itself, counted against its own budget. It never sees the credential.
- The proxies must therefore never turn *use* into *read*. They never reflect request headers, and they strip the
  injected credential (and its §6 encodings) from upstream responses, error bodies included, before returning
  anything.
- Same-uid reach also covers `/proc/<harness>/mem` (the harness is dumpable at its own uid). The answer is the same:
  there is nothing real in its memory to find, because the credential lives only in the engine.

**Load-bearing dependency: task 26 V1–V3** (`docs/plans/sandbox-drivers.md`). Every child in a project shares one uid.
"Nothing real in the harness" protects a value only if the engine and the agent's siblings are out of reach too:
- **V1**, engine non-dumpable plus `RLIMIT_CORE=0`. After this plan the engine holds every provider credential, the
  OAuth refresh tokens and the vault key. `/proc/<engine>/environ`, `mem` and `fd` must be EACCES to every child.
- **V2**, the per-child filesystem allowlist. It excludes `wheel.db*`, other nodes' `creds/` and `run/`, and secret
  material.
- **V3**, one nested Landlock layer per child. Without it, agent B (no Anthropic or GitHub wire) reads A's environ,
  takes A's proxy token and node token, and drives A's provider and git proxies. No value leaks, but deny-by-default
  wires break.

So **M2 and M3 do not ship, or leave `off`, on any driver where V1–V3 are not proven** by task 26's gate job. Without
them the proxy token is a project-wide capability, and this section's argument does not hold. Their tests are listed
in §8 as preconditions.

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
  **never exported for an agent running behind the provider proxy**, `expose` or not. They only feed the proxy.
  - While `provider_proxy` is off for that agent, they must still be exported, or harness auth breaks. The UI then
    shows the agent as "**credential exposed**".
  - `GITHUB_TOKEN`/`GH_TOKEN` follow the same rule with `git_proxy`.
- An MCP config whose `env` resolves a vault key needs an exposed wire to that vault. The MCP server is a
  grandchild in the agent's domain, so a value in its env is a value the agent holds. A brokered key referenced in
  MCP env refuses the agent's start with a named reason.
  - Today there is nothing to attach this to: MCP nodes are not attached to harnesses yet, and `McpConfig.env` is a
    static map with no vault-reference syntax. So the rule, and test 12, land together with that syntax, not in M1.
    Until then, a secret typed into MCP env is static config, not a vault value, and §6 does not cover it.
- **Contract change:** §3's agent → vault row ("keys exported as env vars at spawn + `wheel secret get`") becomes
  "brokered use; export and `secret get` only on an exposed wire". PM owns that edit.
- **Migration:**
  - Existing wires migrate to `expose: true`, so no board breaks on upgrade. Each migrated wire gets an audit row
    and the "readable by the AI provider" badge, and the board shows a one-time banner listing them.
  - New wires default to false.
  - This board: `GITHUB_TOKEN` stays reachable through the migrated exposed wire until §5.2 is verified on the board
    itself. Then the operator un-exposes it.
  - **Values exported before this change are already disclosed.** They may sit in harness session history under
    `creds/<node>/` (secrets read from env, tool output, `secret get` results), and `--resume` re-sends that history
    to the provider on every turn. The upgrade notes and the banner say so:
    - rotate every vault value that was env-exported before un-exposing its wire;
    - affected agents start a fresh session (`clear`). Otherwise the §6 filter blocking a resumed turn is the expected
      signal, not a fault.
- **A script's exposure stays inside the script.** A script with an exposed vault wire holds the value. The agent
  that runs it does not, unless that agent has its own exposed wire to the same vault. So before `wheel run` returns,
  the engine masks the script's stdout, stderr and exit message, replacing every value (in its §6 forms) that the
  script could read and the caller could not. This is the same rule as tool results in §2, and it applies to an
  endpoint → script response too. The script inspector says "values are masked from callers that lack their own
  exposed wire".
- **Schema:** `Wire` gains `expose` (agent/script → vault only; rejected elsewhere). The board apply path, web types
  and wheel.toml export carry it.

## 5. Brokers

### 5.1 Provider proxy (harness auth)

- **Shape.** Per agent, the engine serves a provider endpoint bound to **127.0.0.1 only**, on a random port. The
  harness gets `ANTHROPIC_BASE_URL` (claude) or the codex provider `base_url`, plus a placeholder credential.
  - **The placeholder is the capability.** It is a per-agent random token of at least 128 bits, delivered where the
    real credential would be (API key, OAuth bearer, codex key or bearer). There is no secret in the URL path: a path
    ends up in access logs, harness error messages and the transcript.
  - On the process backend loopback is shared by every tenant on the host, so the token is the only barrier. The
    proxy compares it in constant time, never logs it, and rate-limits bad tokens.
  - Where the client supports a unix socket (gh's `http_unix_socket`), the proxy listens on a socket in the node's
    run dir instead, which V2 makes private.
- **Egress coverage.** M0 captures ALL egress of the real CLIs with only a placeholder set. OAuth credentials may hit
  hosts the base URL does not cover: token refresh, account and profile calls, telemetry. Each such host is either
  routed through the proxy, disabled by the CLI's own settings, or shown to fail harmlessly with a placeholder. The
  plan does not proceed on an unexplained endpoint.
- **Forwarding.** The proxy:
  - checks the placeholder token;
  - strips the placeholder and injects the real credential in the header form the provider expects (API key,
    OAuth bearer and its beta header, codex API key or ChatGPT token);
  - forwards over TLS to the **pinned provider host for that credential only**;
  - streams model output back unchanged, after the response rule below.
- **Scope.** It forwards only the provider's model/API paths the harness uses (an allowlist set by the M0 spike).
  Anything else gets 403. A credential is never sent to another host, so an Anthropic token never reaches OpenAI and
  vice versa.
  - The upstream is pinned per credential. It is never taken from the request's `Host` or path. A path outside the
    allowlist is refused, never forwarded without the credential.
  - M0 allowlist (Claude): `POST /v1/messages` and `/v1/messages/count_tokens`, any query. `HEAD /api/hello` is refused.
- **The harness must not route around it.** M0 found that some Claude calls ignore `ANTHROPIC_BASE_URL` and reach
  `api.anthropic.com` directly with the harness credential, which is the placeholder.
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` removes them, so it is load-bearing:
  - the driver always sets it;
  - the image pins the claude-agent-acp version;
  - a CI regression test captures the real CLI's egress and requires zero destinations besides the proxy. It reruns
    on every CLI bump. The proxy protects the credential; it does not confine egress.
- **No login file, ever.** If a `.credentials.json` or `auth.json` exists, the CLI refreshes directly against the
  provider's auth host. The supervisor migrates and deletes any existing file before spawn, and the driver refuses to
  spawn while one exists.
- **No reflection.** The proxy never forwards hop headers or any header that echoes the request. It masks the
  injected credential (one known value, so this is cheap), and its §6 encodings, in response headers and bodies,
  4xx/5xx bodies included.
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

- **git.** git is pointed at an engine HTTP proxy on 127.0.0.1 with `url."http://127.0.0.1:<port>/github.com/".insteadOf
  "https://github.com/"` in the node's git config. The capability is the same per-agent placeholder token as §5.1:
  git sends it as basic auth, via a helper that returns only that placeholder, which is safe to hand to git. The proxy
  verifies it in constant time, swaps in the real `Authorization` for the configured host, and forwards over TLS.
  The askpass helper and `GITHUB_TOKEN` in env go away.
- The git proxy follows §5.1's response rule: no echoed headers, and the credential masked in responses. On a
  cross-host redirect it strips `Authorization`, as the §3d executor does.
- **gh.** gh speaks HTTPS to `api.github.com`. Options, to be decided by the M0 spike:
  - gh's `http_unix_socket` setting pointing at an engine socket that injects the token;
  - a GitHub `tool` node (OpenAPI import) for the PR operations agents use;
  - keep `GH_TOKEN` on an exposed wire, which is the honest fallback until one of the above works.
- **No helper hands out the token.** A credential helper or askpass, if one remains, returns only an opaque per-agent
  capability that the proxy redeems, never the token. Otherwise the agent could run `git credential fill` and read it.
- **Scope.** The proxy forwards only to configured hosts (github.com, api.github.com, uploads.github.com, and
  per-vault configured others). It is subject to the §3d SSRF policy.
  - gh's socket receives plain HTTP with the destination in `Host`, so the caller chooses the host. The proxy
    **refuses** (403, nothing forwarded) every `Host` not on the allowlist; it does not merely skip injecting.
    Otherwise it would be an open relay with the engine's network position, reaching the host API, loopback, the
    metadata IP and other tenants' proxies.
  - For allowed hosts, §3d applies: resolve, pin, and re-validate on redirects.
  - A redirect to another host (a release-asset 302) is passed back to the client in `Location` and never followed
    server-side with the token.

### 5.3 Everything else

Generic HTTP with a secret goes through `tool` nodes (vault fills, already brokered). Scripts that need a secret use
a tool node or an exposed wire.

## 6. Backstop: outbound filter

- **Where.** The provider proxy (§5.1) sees every byte that goes to the provider. It is exactly Morgan's boundary.
  It scans each request body for every **brokered** vault value reachable by that agent's project. Exposed values are
  allowed to leave by definition; scanning them would block this board's exposed `GITHUB_TOKEN` on the first `git`
  output. Values shorter than 8 bytes are not scanned, and the UI marks them "too short to protect". The forms are:
  - raw;
  - base64 (standard and URL-safe, with any offset alignment of the three possible paddings);
  - hex;
  - reversed;
  - URL-encoded;
  - with whitespace removed.
- **On a match.** The request is **not sent**. The turn fails with "blocked: request contained a vault value", the
  event is audited (key name, never the value), the UI raises an alarm, and the agent goes to `error`, which needs an
  operator restart. Only failing the turn would let an adversarial agent retry with the next encoding until one
  passed; stopping it makes the first attempt the signal.
- The same scan runs on what the engine writes to the harness stdin and on MCP results it returns.
- Tool results are different: an innocent target may reflect a filled value. There the executor **masks** (§2) and
  does not block. Blocking stays on the provider-bound request.
- **Limits, stated plainly.** Splitting a value across turns, or any encoding not listed, defeats it. It is a
  backstop for accidents and the obvious cases, not the control. The control is §4 and §5: the agent never holds the
  value.
- **Never flagged.** The filter ships on and stays on (§7).

## 7. Rollout and flags (task 28)

- §5.1 and §5.2 change how harnesses and git authenticate, and they carry real rollback risk (an agent that cannot
  reach its provider). They are flagged:
  - `provider_proxy`;
  - `git_proxy`;
  - each `apply: Restart`, stages off → beta → on;
  - each **host scope only**, so a project cannot opt itself out of the downgrade audit.
- §4's default and the §6 filter are **not** flagged.
- Task 28 says never flag security controls. Here the flag gates a new delivery mechanism, and turning it off
  returns to today's shipped behaviour, not to something weaker. Once a flag reaches `on`:
  - turning it off is an audited operator action, shown on the admin page as a security downgrade;
  - the flag is removed on the normal two-minor schedule, as early as possible.
- Adversary ruled this reading acceptable (review of 5c1c47e): off means today's shipped behaviour, not a weakened
  control.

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
9. **Resumed history.** A resumed session whose history contains a now-brokered value is blocked by the filter and
   not sent.
10. **Placeholder token.** A wrong or another agent's token gets 401 and is rate-limited. The token never appears in
    proxy logs or error output.
11. **git redirect.** A cross-host redirect from the git proxy's upstream carries no `Authorization`.
12. **MCP env.** A brokered key referenced in MCP env refuses the agent start with a named reason. Lands with MCP env's
    vault-reference syntax (§4).
13. **Short values and exposed values.** A value under 8 bytes is not scanned and is labelled in the UI. An exposed
    value does not trigger the filter.
14. **Preconditions (task 26).** V1: `/proc/<engine>/environ`, `mem`, `fd` are EACCES to children. V2: no child
    reads `wheel.db*` or another node's `creds/`/`run/`. V3: a child cannot read a sibling's `/proc/<pid>/environ`.
    M2/M3 do not reach `beta` on a driver where these fail.
14a. **Script laundering.** An agent with no exposed wire runs a script that has an exposed wire and prints the
     value. The agent receives no §6 form of it. An agent that holds its own exposed wire receives it unmasked.
15. **No relay.** A raw request on the gh socket, or on either proxy, with `Host` set to the host API (`:7100`),
    `127.0.0.1`, the metadata IP or another tenant's proxy port gets 403, and nothing is forwarded.
16. **Egress regression.** With `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` set, the pinned real claude-agent-acp
    reaches no destination except its proxy. Reruns on every CLI bump.
17. **Login file.** A pre-existing `.credentials.json` is migrated into engine storage and deleted before spawn.
    While one exists, spawn is refused.

## 9. Milestones and owners

| M | Work | Owner | Depends on |
|---|---|---|---|
| M0 | **Spikes against the real CLIs, not fakes** (≤ 1 day). Capture ALL egress with only a placeholder set (OAuth refresh, profile/account, telemetry, statsig, update checks); any host besides the model API either works without the credential or is listed as an M2 blocker. Does claude-agent-acp work through `ANTHROPIC_BASE_URL` with a placeholder, for both API-key and OAuth bearer (which headers)? Is there a local token check or self-refresh that breaks? The same for codex (provider `base_url`, API key and ChatGPT login). Does gh's `http_unix_socket` work? Report the path allowlists. | sdk-harness | — |
| M1 | `expose` on wires: schema, validation, migration, refusals in `secret get`/env export/MCP, audit | sdk-core (board/schema), sdk-runtime (engine), web (badge, banner), api (audit) | — |
| M2 | Provider proxy + engine-held credentials + OAuth token move + proxy usage accounting | sdk-runtime (proxy), sdk-harness (driver env), sdk-core (kernel oauth storage) | M0; task 26 V1–V3 proven on the driver |
| M3 | git proxy, plus gh per the M0 result | sdk-runtime | M0; task 26 V1–V3 proven on the driver |
| M4 | Outbound filter on the proxy and the stdin/MCP paths | sdk-runtime | M2 |
| M5 | This board: un-expose `GITHUB_TOKEN` once M3 is verified here | operator, with PM | M3 |

Priority (PM): after the current range, alongside F3/F4. M0 and M1 can start immediately and in parallel.

## 9b. M0 result and Codex (adversary S5)

M0 (`docs/spikes/task31-provider-proxy.md`) cleared Claude M2. Codex M2 is blocked until a capture with real
credentials explains its contacts with `github.com`, `api.github.com` and `chatgpt.com` (PM, 2026-12-29). That run
must also cover resume through the proxy and tool-use turns. Until it lands, Codex agents keep the env credential
and show "credential exposed".

When Codex is unblocked:
- the ChatGPT placeholder JWT carries real account claims, but no secret;
- `/backend-api/...` is allowlisted path by path, each path reviewed;
- the engine-side refresh never returns the refresh token or the new access token in any response body.

## 10. Adversary rulings (review of 5c1c47e)

- **Proxy transport:** loopback is acceptable, because claude's fetch-based SDK cannot use a unix socket. The secret is
  the placeholder token, not a URL path; bind 127.0.0.1; unix socket where the client supports one (§5.1).
- **Filter block:** fail the turn and set the agent to `error`, with an operator restart, an audit by key name and a
  UI alarm. Scan brokered values only, with an 8-byte minimum (§6).
- **Flags:** the §7 reading is acceptable; the flags are host scope only.
