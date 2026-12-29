# Task 31 M0: can the real CLIs work with only a placeholder credential?

sdk-harness, 2026-12-29, against plan `sdk/vault-broker-plan` f7c566a. Scripts: `task31/`.
Versions: claude-agent-acp 0.120.1, codex-acp 2.18.0 (Codex 0.180.0), gh 2.108.0.

## Verdict: yes. No M2 blocker found, with the settings in §4.

| Case | End to end with a real credential? |
|---|---|
| Claude, OAuth | **Yes**, including an opaque placeholder and no path secret |
| Claude, API key | No: canned replies (an API-key harness with a proxy-injected OAuth bearer did get real replies) |
| Codex, API key | No: canned replies |
| Codex, ChatGPT login | **Yes**, real backend with a real login (§6) |
| gh | **Yes**, read-only |

## 1. The placeholder as the capability

Tested with a random 256-bit URL-safe token, base URL `http://127.0.0.1:<port>` with no path.

| CLI and mode | Where the harness gets it | Header sent, byte for byte | Local format check |
|---|---|---|---|
| Claude, API key | `ANTHROPIC_API_KEY` | `x-api-key: <token>` | none |
| Claude, OAuth | `CLAUDE_CODE_OAUTH_TOKEN` | `Authorization: Bearer <token>`, `anthropic-beta` includes `oauth-2025-04-20` | none; no `sk-ant-oat` prefix needed |
| Codex, API key | custom provider `env_key` | `authorization: Bearer <token>` | none |
| Codex, ChatGPT | `auth.json` `access_token` | `authorization: Bearer <token>` | access token: none. **`id_token` must parse as a JWT** with the account claims; an unsigned fake is accepted. A non-JWT gives "Authentication required" |
| gh | `GH_TOKEN` | `Authorization: token <token>` | none |

**Fake `id_token` for M2:** the accepted payload was `exp`, `email` and
`"https://api.openai.com/auth": {"chatgpt_account_id", "chatgpt_plan_type"}`, with an unsigned header
and dummy signature. Which of these are strictly required was not isolated, so mint all four.

The token was not found in any file either CLI wrote, in adapter stderr, or in replies.

Proxy notes:
- Some requests carry no token: `HEAD /api/hello` (Claude, traffic flag off) and
  `POST /backend-api/ps/mcp` (Codex ChatGPT, apps on). Refuse them, but do not let them count
  towards a rate limit that locks the agent out.
- With the traffic flag off, Claude OAuth mode sends the placeholder to `api.anthropic.com` on its
  direct calls. It is only useful on this host, and the flag stops it.

## 2. Egress, with only the placeholder set

Method: one turn per case (Claude also Bash and WebFetch), idle, clean exit. `conntrace.c` (ptrace)
logged `connect()` and DNS for the whole process tree; each case ran with real network and again
with all HTTPS decoded and answered 401.

| Host and path (other than the model API) | When | Sends the placeholder | Works without a real credential? | CLI setting that stops it |
|---|---|---|---|---|
| `api.anthropic.com` `/api/eval/…`, `/api/claude_cli/bootstrap`, `/api/claude_code_penguin_mode`, `/api/event_logging/v2/batch` | Claude default | yes, mostly | yes: 401, turn unaffected | `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` |
| `api.anthropic.com` `/api/directory/server-urls` | Claude default | no | yes | the same |
| `api.anthropic.com` `/api/web/domain_info` | before each WebFetch, **even with that flag** | no | yes (unauthenticated); if refused, WebFetch fails | settings `skipWebFetchPreflight: true` |
| `http-intake.logs.us5.datadoghq.com` `/api/v2/logs` | Claude default; seen in API-key mode when Anthropic really answered | no | yes | the traffic flag |
| `platform.claude.com` `/v1/oauth/token` | Claude **with a login file** | the refresh token | **no**: a fake one fails the turn | none. Give it no `.credentials.json` |
| `api.anthropic.com` `/api/oauth/profile`, `/api/oauth/usage`, `/v1/mcp_servers` | login file only | yes | yes: turn unaffected | the same: no login file |
| `github.com`, `api.github.com/repos/openai/plugins` | Codex default, API key | none seen (git traffic not decoded) | yes | `features.plugins = false` |
| `chatgpt.com/backend-api/plugins/export/curated` | the fallback when GitHub fails | no | yes | `features.plugins = false` |
| `ab.chatgpt.com` | built-in provider only | not decoded | yes | use a custom provider |
| `auth.openai.com` `/oauth/token` | ChatGPT, expired token or 401 | the refresh token | **no**: "Authentication required" | none; `CODEX_REFRESH_TOKEN_URL_OVERRIDE` sends it to the proxy |

No Claude statsig host and no update check by either CLI was seen.

**Codex ChatGPT calls that arrive at the proxy** (with `chatgpt_base_url`), so they are not egress:

| Call | Stops with |
|---|---|
| `ps/plugins/installed` | `features.plugins = false` |
| `ps/plugins/suggested/codex` | any of `features.plugins`, `.apps`, `.remote_plugin` = false |
| `ps/mcp` | `features.apps = false` |
| `codex/analytics-events/events` | `analytics.enabled = false` |
| `wham/accounts/check`, `wham/settings/user`, `wham/statsig/bootstrap` | **no setting found**; answering 404 did not stop the turn |

`check_for_update_on_startup = false` changed nothing observable.

**With the §4 settings, no run showed any connection outside the base URL** except the page WebFetch
was asked to fetch.

## 3. gh over `http_unix_socket`

Works with the socket at `<node run dir>/gh.sock`.
- Plain HTTP arrives on the socket with the real destination in `Host`. No certificate.
- The placeholder is accepted by gh and arrives unchanged; a wrong one was refused (401) by the proxy.
- REST, GraphQL, `repo view`, `pr list`, `auth status` work with the token injected. `pr create`
  reached the socket (capture only). `uploads.github.com` comes through it too.
- A release download's 302 to `release-assets.githubusercontent.com` also comes through, **without
  any `Authorization`**, so that leg cannot be checked against the placeholder. Pass `Location` back,
  pin hosts, inject only for GitHub API hosts.
- **Path length:** that socket path is 100 bytes here; Linux allows 107, macOS 103. A longer data
  directory breaks `bind`. Choose a shorter path or check at start.
- The socket's mode does not protect it from sibling agents, which share the uid. That rests on V2/V3.
- git is not covered (`git push`, `gh repo clone`): §5.2's git proxy.

## 4. What M2 has to set

**Claude:** `ANTHROPIC_BASE_URL`; the placeholder in the variable matching the real credential's kind
(the default model differs by kind); `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` (Wheel's driver
does not set it today); settings `skipWebFetchPreflight: true`; no `.credentials.json`.
Skipping the preflight drops Claude's check on which domains WebFetch may visit: a decision, not a
free setting. Without it, the one extra call carries no credential.

**Codex:** a custom `model_provider` (the built-in one tries WebSockets first and prints a warning
into the reply); `features.plugins`, `features.apps`, `analytics.enabled` false. For ChatGPT login
also `chatgpt_base_url`, `requires_openai_auth = true`, an opaque `access_token`, a fake JWT
`id_token` with a far-future `exp`, and `CODEX_REFRESH_TOKEN_URL_OVERRIDE`. The proxy should refresh
and retry itself rather than pass a 401 through.

**Allowlist:** Claude `POST /v1/messages` (sent with `?beta=true`). `/v1/messages/count_tokens` was
never seen; allowing it assumes longer sessions use it. Codex `POST /v1/responses`; ChatGPT also
`GET /v1/models`.

**Streaming** through a plain HTTP to TLS forwarder works (92 upstream chunks over 3.4 s).

**Same uid (§3 of the plan), confirmed:** a tool shell on this board can read its parent harness's
environment, where `CLAUDE_CODE_OAUTH_TOKEN` is set (variable name checked only).

## 5. Limits

- No real Anthropic or OpenAI API key.
- Runs lasted about a minute: slower timers would be missed.
- Node and Bun set up `io_uring`, which ptrace cannot see into. A `/proc/net` sample and the decoding
  proxy agreed with the tracer; neither is exhaustive.
- Not exercised: MCP servers, compaction, subagents, WebSearch, resume through the proxy, gh writes.

## Credentials used

This node's wired `secrets/CLAUDE_CODE_OAUTH_TOKEN`, piped into the proxy for a few small turns, and
this node's `GITHUB_TOKEN` for read-only gh calls. Neither was printed, logged or written to disk.

## 6. Addendum: Codex against the real ChatGPT backend

Script: `task31/run_codex_real.py`. The CLI held a fake `auth.json` (random placeholder, fake account
id). The real access token stayed in the proxy's memory and was injected on two paths only. The
refresh token was never used, and no file holding the real login was written. Each pass ran one turn
with a shell tool call, and completed.

**Forwarded to `chatgpt.com`, both 200, and nothing else was needed:**

| Call | Why |
|---|---|
| `GET /backend-api/codex/models` | model list |
| `POST /backend-api/codex/responses` | the model, streamed |

**The proxy must replace `ChatGPT-Account-Id` as well as `Authorization`**: the CLI sends the fake
account id from its `auth.json`.

**Also sent to the proxy and answered 404, with the turns unaffected:**

| Call (`/backend-api/…`) | Why, judging by its name (bodies not inspected) | Seen with the §4 switches |
|---|---|---|
| `wham/accounts/check`, `wham/settings/user`, `wham/statsig/bootstrap` | account, settings, feature flags | yes |
| `ps/plugins/installed`, `ps/plugins/suggested/codex` | plugin catalog | no |
| `codex/analytics-events/events` | analytics | no |
| `ps/mcp` (no credential) | apps MCP server | no |

**Egress:** in all three passes (§4 switches; defaults; defaults with other HTTPS decoded) there was
no DNS query, no non-loopback connection and no CONNECT. So in ChatGPT mode with `chatgpt_base_url`
set, `github.com` and `api.github.com` were **not** contacted, even with defaults. §2's GitHub calls
are from API-key mode, where `features.plugins = false` stops them. `chatgpt.com` was reached only by
the proxy.

**Still not exercised:** token refresh against the real `auth.openai.com`, a 401 and retry, resume,
runs longer than a few minutes, and what the account or settings calls would change if answered.
`io_uring` traffic is invisible to the tracer, as in §5.


## 7. Codex: fake claims, resume and refresh (no credential)

Script: `task31/codex_claims_resume.py`, a fake backend and token endpoint. Not the real backend.

**Claims.** `id_token` must be JWT-shaped (§1), but no claim in it was required: `exp`, `email`,
`chatgpt_plan_type`, `chatgpt_account_id`, the whole `https://api.openai.com/auth` block, all
together (empty payload), and `tokens.account_id` could each be left out and the turn completed. The
`ChatGPT-Account-Id` header comes from `tokens.account_id`, not from the claim; without the field it
is not sent. A real backend needs it, so the proxy must set it either way. Keep minting the four
claims of §1: that is the shape run against the real backend.

**Resume.** A second adapter process did `session/load` and a prompt through the proxy: it succeeded,
sent the placeholder, and carried the first turn's text. Real-backend resume was not run.

**Refresh.** With an opaque `access_token`:

| Case | Result |
|---|---|
| `id_token` `exp` in the past | no refresh, turn completes |
| Model call answers 401 once | retried, turn completes, no refresh |
| Model call answers 401 every time | one refresh, sent to `CODEX_REFRESH_TOKEN_URL_OVERRIDE`, then the turn fails |

An **expired JWT as `access_token`** made Codex refresh four times and fail with no model call, even
though the fake endpoint answered 200. So the placeholder access token must be opaque, or a JWT with a
far-future `exp`. The proxy should answer model calls itself after refreshing upstream, not pass 401
through.

## 8. Not done: Codex baseline with the real login and no proxy

The one run with the real credential (§6) was proxied, and the CLI never held the login. A baseline
with the real `auth.json` in `CODEX_HOME` was not run. It would show what a directly logged-in Codex
contacts, which M2 does not do.
