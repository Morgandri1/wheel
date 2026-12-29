# Task 31 M0: can the real CLIs work with only a placeholder credential?

sdk-harness, 2026-12-29. Scripts: `task31/`. Versions: claude-agent-acp 0.120.1, codex-acp 2.18.0
(Codex 0.180.0), gh 2.108.0.

## Verdict

| Case | Result | End to end? |
|---|---|---|
| Claude, OAuth token | Works | **Yes**, real turns through the proxy |
| Claude, API key | Works | No: canned replies. But an API-key harness with a proxy-injected **OAuth** bearer got real replies |
| Codex, API key | Works with a custom `model_provider` | No: canned |
| Codex, ChatGPT login | Works with two settings, plus an override for refresh | No: canned, fake tokens |
| gh | Works through `http_unix_socket` | **Yes**, read-only |

## 1. claude-agent-acp

`ANTHROPIC_BASE_URL=http://127.0.0.1:<port>/<secret>`; the CLI appends its paths after the secret.

**(a) API key:** `x-api-key`, no `Authorization`.
**(b) OAuth** (`CLAUDE_CODE_OAUTH_TOKEN` placeholder): `Authorization: Bearer`, with `anthropic-beta`
containing `oauth-2025-04-20` among other betas. The proxy should pass the header through.

**(c) Local checks, refresh, other hosts.**
- No local format check: the string `placeholder` was accepted in both modes.
- No refresh with an environment token. On 401 it retried, then failed the turn with ACP
  "Authentication required".
- **Some calls ignore the base URL** and go straight to `api.anthropic.com`, carrying the harness's
  credential: `/api/eval/…`, `/api/claude_cli/bootstrap`, `/api/claude_code_penguin_mode` (API key),
  `/api/event_logging/v2/batch` (OAuth), `/api/directory/server-urls` (no credential).
- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` removed all of these (one more call is in §5).
  Wheel's ACP driver does not set it today. **M2 should.**
- With it unset they reach Anthropic holding the placeholder, and a real turn still succeeded.
- With it unset in API-key mode, a CLI warning about the non-Anthropic URL was appended to the reply.
- **A native login file (`.credentials.json`) is unsafe here.** The CLI then calls
  `platform.claude.com/v1/oauth/token` and `/api/oauth/profile` directly even with the flag set
  (and `/api/oauth/usage` without it). The harness must get an environment placeholder and no login file.

**(d) Streaming** through the HTTP to TLS forwarder works: 92 upstream chunks over 3.4 s, 95 ACP
message chunks.

**(e) Allowlist:** `POST /v1/messages` (sent as `?beta=true`). `HEAD /api/hello` (no credential)
appears when no `HTTP(S)_PROXY` is set; refusing it was harmless. `/v1/messages/count_tokens` was
never observed; allowing it is a guess that it is needed in longer sessions.

The default model differed between API-key and OAuth mode, so use the placeholder matching the real
credential's kind, though the mismatch did work.

## 2. codex-acp

All canned. Placeholders: any string for an API key.

**API key.** A custom provider (`base_url`, `env_key`, `wire_api="responses"`):
`Authorization: Bearer` on `POST /v1/responses`. Use a custom provider, not the built-in one with
`openai_base_url`: the built-in first tries WebSockets (`GET /v1/responses`, 15 attempts) and prints a
fallback warning into the reply.

**ChatGPT login.** `auth.json` tokens must be JWT-shaped with account claims; plain strings give
"Authentication required". Needs **both** a custom provider with `requires_openai_auth = true` and
`chatgpt_base_url`. Then:
- `POST /v1/responses` and `GET /v1/models` carry the bearer to the proxy.
- Many `/backend-api/…` calls (account check, settings, plugins, analytics, statsig) also arrive at
  the proxy. Answering them 404 did not stop the turn.
- With the provider override alone, those go straight to `chatgpt.com` with the bearer.
- With `chatgpt_base_url` and the built-in provider, the turn failed ("workspace routing
  discovery").
- **Refresh goes direct to `auth.openai.com/oauth/token` by default**, on an expired token and after a
  401. `CODEX_REFRESH_TOKEN_URL_OVERRIDE` sends it to the base URL instead (tested, §5).

**Other hosts.** Even in API-key mode Codex contacted `chatgpt.com` (plugin export, no credential
seen), `github.com` and `api.github.com`; the built-in provider also `ab.chatgpt.com`. The GitHub and
statsig connections rejected the test certificate or were not decoded, so their contents are unknown.

**Allowlist:** `POST /v1/responses`; ChatGPT mode also `GET /v1/models`.

## 3. gh

`gh config set http_unix_socket <path>`: yes.
- The socket receives **plain HTTP**, with the real destination in `Host`. No certificate needed.
- A placeholder `GH_TOKEN` is accepted and sent as `Authorization: token …`.
- REST, GraphQL, `repo view`, `pr list`, `auth status` worked with the token injected by the proxy.
- `pr create` reached the socket (capture only; no write was made).
- `uploads.github.com` also came through the socket.
- A release download's 302 to `release-assets.githubusercontent.com` came through too, without
  `Authorization`. The proxy must pass `Location` back, pin hosts by `Host`, and inject the token only
  for GitHub API hosts.
- The allowlist is by host and method; REST paths are too varied to list.
- **git is not covered:** `gh repo clone` and `git push` use git, which needs the §5.2 git proxy.

## 4. For the plan

1. §3 is confirmed on this board: a tool shell can read its parent harness's environment, where
   `CLAUDE_CODE_OAUTH_TOKEN` is set (checked by variable name only).
2. M2 driver env (sdk-harness): the settings listed at the end of §5.
3. §5.1's "moves tokens out of `.credentials.json` / `auth.json`" is required, not optional: a CLI
   holding a refresh token talks to the auth host itself.
4. Nothing here stops a harness from connecting elsewhere. The proxy protects the credential by the
   harness not having it; it does not confine egress.

## 5. All egress, with placeholders only

Method: each CLI ran one turn (Claude also Bash and WebFetch), idled about 45 s and exited cleanly.
`conntrace.c` (ptrace) logged every `connect()` and DNS query of the process tree. Each case ran
twice: with real network and no proxy variables, and with all HTTPS decoded by the capture proxy and
answered 401. "Credential" means the placeholder string was found in headers, query or body.

| CLI, host | When | Carries credential | Setting that stops it | With a placeholder |
|---|---|---|---|---|
| Claude, `api.anthropic.com` direct: `/api/eval/…`, `/api/claude_cli/bootstrap`, `/api/claude_code_penguin_mode`, `/api/event_logging/v2/batch` | default | **yes** (some event batches: no) | traffic flag | 401, turn unaffected |
| Claude, `api.anthropic.com/api/directory/server-urls` | default | no | traffic flag | turn unaffected |
| Claude, `api.anthropic.com/api/web/domain_info` | before a WebFetch, **also with the traffic flag** | no | `skipWebFetchPreflight: true` in settings | real server: fetch works; a 401 makes WebFetch fail |
| Claude, `http-intake.logs.us5.datadoghq.com/api/v2/logs` | default; seen in API-key mode, only when Anthropic really answers | no | traffic flag | turn unaffected |
| Claude, `platform.claude.com/v1/oauth/token` | login file only | **yes, the refresh token** | none | fake token: the turn fails, "Authentication required" |
| Claude, `/api/oauth/profile`, `/api/oauth/usage`, `/v1/mcp_servers` | login file only | **yes** | `usage`: traffic flag. `profile`, `mcp_servers`: not by the flag | 401, turn unaffected when the model call succeeds |
| Codex, `github.com` and `api.github.com/repos/openai/plugins` | default, API-key mode | none seen (`github.com` git traffic was not decoded) | the off switches below | turn unaffected |
| Codex, `chatgpt.com/backend-api/plugins/export/curated` | when GitHub is unreachable | no | off switches | turn unaffected |
| Codex, `ab.chatgpt.com` | built-in provider only (§2) | unknown, not decoded | use a custom provider | turn unaffected |
| Codex, `auth.openai.com/oauth/token` | expired token or 401 | **yes, the refresh token** | none; redirect with `CODEX_REFRESH_TOKEN_URL_OVERRIDE` | refused: "Authentication required" |

In ChatGPT mode with `chatgpt_base_url`, everything else (account check, settings, models, statsig
bootstrap, and by default plugins and analytics) arrived at the base URL, not at other hosts.

**Result.** With placeholder-in-environment and these settings, no run showed any connection outside
the base URL except the page WebFetch was asked to fetch:

- Claude: `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, settings `skipWebFetchPreflight: true`, no
  `.credentials.json`. Note that skipping the preflight drops Claude's domain safety check.
- Codex: custom provider; `chatgpt_base_url` and `CODEX_REFRESH_TOKEN_URL_OVERRIDE` for ChatGPT
  login; `check_for_update_on_startup = false`, `[analytics]` and `[feedback]` `enabled = false`,
  `[otel]` exporters `none`, `[features]` `plugins`, `apps`, `remote_plugin`, `plugin_sharing`,
  `tool_suggest` false. These were switched off together; which one stops which call was not isolated.

**Limits.** Node and Bun set up `io_uring`, whose connections `ptrace` would not see; a `/proc/net`
sample and the decoding proxy agreed with the tracer, but neither is exhaustive. Runs lasted about a
minute, so slower timers (periodic update checks) would be missed. Real credentials may make a server
enable behaviour that placeholders do not. Not exercised: MCP servers, compaction, subagents,
WebSearch.

## Not tested

Real Anthropic API key; any real OpenAI or ChatGPT credential (real backends may insist on calls that
were answered 404 here); tool-use turns, compaction, subagents, WebFetch/WebSearch; resume through the
proxy; gh writes; the git proxy.

## Credentials used

`CLAUDE_CODE_OAUTH_TOKEN` from the `secrets` vault wired to this node, piped from `wheel secret get`
into the proxy (a few tiny turns and one 250-number reply); this node's `GITHUB_TOKEN` for read-only
gh calls. Neither was printed, logged or written to disk.
