# Task 32: extension-loaded model providers

Primary editor: sdk-extensions. Status: **draft for adversary review. No code.**
Base: `main` 9da695c. Builds on task 30 (`sdk/script-languages-plan` fa5f2bd, `sdk-core/t30-m0` c3f3f75,
`sdk-runtime/t30-m0` a973422), task 31 (`sdk/vault-broker-plan` 0f26981) and task 28 (`sdk/releases-flags-plan`).

Sections §4 (types), §6 (built-ins), the load-order and storage parts of §5 and §7, and the API parts of §7 belong to
sdk-core, sdk-harness, sdk-runtime and api. They are drafted here from the code; **their own text has not been received
yet** and replaces the draft when it arrives.

## 1. Goals and non-goals

Goals:
1. A model-provider registry in the engine. Each provider carries its own registry of agent adapters. It replaces the
   closed `Harness` enum and the fixed `AcpAdapter` list.
2. Extensions contribute providers, loaded when the engine loads its components.
3. The host operator can fetch extensions, and a project admin can enable or disable them, through the API and the
   `wheel` CLI.
4. Claude and Codex are built-in providers in the same registry, with no behaviour change.

Non-goals (v1):
- In-process third-party code: no `dlopen`, no WASM host, no scripting inside the engine.
- Extension-supplied codecs, listeners or dialers from a fetched extension (§3.3).
- Extension OAuth or device-code login flows. Installed providers authenticate with a key from a vault or the
  node's stored token.
- A marketplace, search, automatic updates, or signature infrastructure.
- Long-running extension services. A provider runs only as an agent's child.

## 2. Today

| Where | What is closed |
|---|---|
| `wheel-board/src/node.rs:154` | `enum Harness { Claude, Codex }` |
| `wheel-std-extensions/src/harness/acp.rs:58` | `enum AcpAdapter`, with pinned npm packages and program names |
| `harness/mod.rs` `DriverRegistry` | A second registry, keyed by the enum, separate from `wheel_core::Extensions`. `register` silently replaces. |
| `wheel-kernel/src/auth.rs` | Credential variable, token classification, login-store paths and config-dir env are `match harness` |
| `wheel-board/src/state.rs:342` | `CREDENTIAL_KEYS` is a fixed array |
| `env_names.rs` (task 31) | `ENGINE_SET` is fixed, including `CLAUDE_CONFIG_DIR` and `CODEX_HOME` |

In the default (`full`) build, `default_registry` registers `ClaudeDriver` and then **replaces it** with the ACP driver
for Claude. Both providers therefore run through ACP adapters today. "No behaviour change" means keeping exactly that
selection per Cargo feature set.

## 3. Extension format and manifest

### 3.1 Two kinds of extension, one registry

| | Compiled (task 30) | Installed (this plan) |
|---|---|---|
| Form | Rust crate linked into an engine binary | Archive: manifest plus files, pinned by SHA-256 |
| Arrives by | Reviewed image build | Host operator fetch, at runtime |
| Trust | Engine code | **Untrusted**: the same as agent-run code |
| May register | Agents, programs, codecs, listeners, dialers, providers | Providers only in v1 |
| Runs | In process | Only as a child process, never in the engine |

**This amends task 30's M0 statement** that there is no loading at runtime and that all extension code carries engine
trust. It stays true for code in the engine process. An installed extension is data that the engine reads, plus files
that only a child process executes. Morgan should confirm the amendment (Q1).

### 3.2 Archive and manifest

A `.tar.gz` containing `wheel-extension.json` at the root and a `files/` tree. It must be self-contained: dependencies
are bundled, and **nothing is installed or run at fetch time** (no npm install, no lifecycle scripts).

```json
{
  "manifest_version": 1,
  "name": "acme-models",
  "version": "1.2.0",
  "min_engine": "0.2.0",
  "providers": [{
    "id": "acme",
    "display_name": "Acme",
    "default_agent": "default",
    "agents": [{
      "id": "default",
      "protocol": "acp",
      "runtime": "node",
      "entry": "files/agent.js",
      "args": []
    }],
    "credentials": [{ "key": "ACME_API_KEY", "required": true }],
    "config_dir_env": "ACME_HOME",
    "env": { "ACME_TELEMETRY": "off" },
    "models": [{ "id": "acme-large", "display_name": "Acme Large" }]
  }]
}
```

Rules, checked at fetch and again at every load (unknown fields are refused):
- `name`, provider `id`, agent `id`: `^[a-z][a-z0-9-]{0,31}$`. `claude` and `codex` are taken.
- `protocol`: `acp` only in v1. `ClaudeDriver`'s stream-json parser is Claude-specific, and one protocol means one
  parser to harden.
- `runtime`: `node` (the image's pinned interpreter runs `entry`) or `binary` (`entry` is executed directly).
- `entry`: a relative path inside `files/`; no `..`, no absolute path, not a link.
- `args`: fixed strings. No templating; no prompt, secret or caller value is ever placed in argv.
- `env`: fixed, non-secret strings. A name refused by `reserved_env_name` is refused here too, so a manifest cannot set
  `PATH`, `HOME`, `WHEEL_*`, loader variables, proxies, CA files or a provider base URL (Q4).
- `credentials[].key`: passes `valid_env_name`, is not reserved, is not `CLAUDE_OAUTH_SESSION`, and is not claimed by
  another registered provider.
- `config_dir_env`: passes `valid_env_name`, not reserved, not a credential key, unique across providers.
- `models`: informational, for the UI. The node's `model` string still goes to the agent as today.

The auth probe that the task brief mentions is left out of v1 (Q5).

### 3.3 Codecs, listeners, dialers, programs

- **Codecs, listeners, dialers: built-in and compiled extensions only.** They are Rust trait objects that see every
  message or open the engine's own sockets. Supplying them from a fetched archive would need in-process code. An
  out-of-process codec protocol would be a new security surface with no user asking for it.
- **Programs (script languages):** task 30's `ScriptLanguage` returns data only, so a manifest can express it later
  (`languages: [...]`). The same R1 to R5 rules would apply. Not in v1 (Q2). The manifest reserves the key.

## 4. Registry and types (draft for sdk-core)

- `ProviderId(String)`, with the pattern above. It serializes exactly as today's enum: `"claude"`, `"codex"`.
  `AgentConfig.harness` keeps its field name.
- `Provider { spec: ProviderSpec, agents: BTreeMap<AgentId, Arc<dyn HarnessDriver>>, default_agent, auth: Arc<dyn ProviderAuth> }`.
  `ProviderSpec` is plain data (display name, credential keys, config-dir env, models), and the manifest types
  deserialize into it.
- `Extensions::register_provider(id, provider)`, with the same duplicate and freeze rules as every other kind: a second
  claim on a provider id, credential key or config-dir variable is a startup error naming both.
- **One registry.** `DriverRegistry` goes away, or becomes a read-only view of the frozen `Extensions`. This needs the
  `HarnessDriver` contract (and `SpawnSpec`, `StartupFailure`, the event type) to be nameable from `wheel-core`, which
  already depends on tokio. The alternative, a factory outside the registry, is a fork (Q3).
- `ProviderAuth` covers what `auth.rs` now does by `match`: credential variable for a stored token, token
  classification, login-store detection, config preparation and whether a login flow exists. Claude and Codex implement
  it with today's code. Installed providers get one generic implementation: one declared key, API-key mode.
- `Registration` is a `fn` pointer on t30-m0 and cannot carry manifest data. It becomes a boxed `Fn`, or `Extensions`
  gains `install_manifest(&Manifest, dir)`. Either way the registrant name is `name@sha256`, so clash errors name it.
- Registry-derived sets replace the constants: credential keys (`is_credential_key`) and engine-set names (the static
  list plus every provider's config-dir variable). `wheel-board` stays free of the registry: the sets are passed in.
- **Back-compat:** `harness` becomes a string in the schema. An unknown value loads, renders, renames and deletes, and
  refuses to start with `409 provider_unavailable` (the task 30 M2 rule). Create, patch and import of an unknown value
  get `400 unknown_provider`. **It never falls back to another provider.** Queued messages stay queued.

## 5. Loading path (task 30 generalised)

One path, extending `wheel_engine::EngineBuilder`:

1. `EngineBuilder::default()` installs the standard extensions, which now include providers `claude` and `codex`.
2. A compiled binary adds its own `.extension(name, register)`, unchanged from task 30.
3. New: `run()` reads `WHEEL_EXTENSIONS` (the enabled list, `name@sha256` pairs) and `WHEEL_EXTENSIONS_DIR`, verifies
   each extension (§8.1), parses its manifest and installs it through the same `Extensions::install`, in name order.
4. `freeze()`. Then components are built, and the supervisor takes its drivers **from the same frozen registry** as
   `EngineComponents`.

- A clash or a malformed `WHEEL_EXTENSIONS` value is a startup error.
- **A listed extension that is missing or fails verification is skipped, loudly**, not fatal: its provider's agents
  take the `409 provider_unavailable` path, and `/v1/engine` and the board name the reason. One bad download must not
  take a whole project down (Q6).
- The list is read once. Enabling or disabling needs an engine restart, with the existing drain.
- The embedded wheeld runner and the host's spawn use the same builder.
- `GET /v1/primitives` gains `providers` (id, display name, agents, models, credential key names, source and hash).

## 6. Built-in providers (draft for sdk-harness)

- `claude` and `codex` register through `register_provider` in wheel-std-extensions, feature-gated as today. Claude
  carries the agents `acp` and `cli` (the direct `ClaudeDriver`); the default is `acp` when `harness-acp` is built,
  else `cli`. Codex carries `acp`. This reproduces today's replacement explicitly.
- No per-node agent choice in v1: a node gets the provider's default (Q7).
- `AcpDriver` takes a data description (program, args, config-dir variable, extra env, login CLI if any) in place of
  `AcpAdapter`. The two built-ins are two such descriptions with the current values: the image's `codex-acp` and
  `claude-agent-acp` programs (versions pinned in `Dockerfile.host`), `CODEX_HOME`/`CLAUDE_CONFIG_DIR`, `IS_SANDBOX=1`.
- `HarnessDriver::kind()` returns a `ProviderId`. `HarnessDriverAdapter` stops hard-coding Claude.
- The builder stays on the built-in Claude CLI and never proposes an installed provider.

## 7. Host fetch and enable (API and CLI)

### 7.1 Who can do what

| Action | Who | Notes |
|---|---|---|
| fetch, remove | **Deployment operator only** | API: `WHEEL_OPERATOR_USER_ID` match (task 28 §2.4), 404 otherwise. Host: bearer. |
| list installed, show manifest | Operator; project admin sees the installed list | |
| enable, disable | Project **admin** tier, only among host-installed | 404 below admin |
| anything | Agents, scripts, node tokens | **No route, CLI verb or MCP tool.** Board apply, import and templates cannot enable or install. |

### 7.2 Storage and contract (draft for sdk-runtime and api)

- Host store: `<host data>/extensions/<name>/<sha256>/`, owned by the host (root in process mode), directories and
  files not writable by any project uid, mounted read-only in docker mode. Two versions can coexist.
- `POST /host/v1/extensions {url | upload, sha256}`, `GET /host/v1/extensions`, `DELETE /host/v1/extensions/{name}/{sha256}`
  (409 while any project enables it).
- `PUT /host/v1/projects/{id}` carries the project's enabled list; the host refuses entries it does not hold and sets
  `WHEEL_EXTENSIONS` in the spawn contract. The API stores the list in Postgres with an audit row
  (`actor, project, name, sha256, action, ts`).
- Public API: `GET|POST|DELETE /v1/admin/extensions`, `GET /v1/projects/:id/extensions`,
  `PUT|DELETE /v1/projects/:id/extensions/:name {sha256}`. The response says running and saved state, as flags do.
- Disabling a provider that agents use is allowed, and the response lists those agents. They stop being startable
  after the restart.

### 7.3 CLI

```
wheel extension ls [--project <id>]
wheel extension show <name>[@<sha256>]          manifest and file list, for review before enabling
wheel extension fetch <url|file> --sha256 <hex>
wheel extension enable  <name>@<sha256> --project <id>
wheel extension disable <name> --project <id>
wheel extension rm <name>@<sha256>
```

- `--sha256` is required. The CLI never trusts a hash served next to the download, and prints what was stored.
- These are **operator commands** and must never use the node token. Today `Engine::from_env` always reads
  `WHEEL_TOKEN_FILE`; `extension` takes its own path: `--api-url` (or `WHEEL_API_URL`) and `--token-file` (or
  `WHEEL_API_TOKEN_FILE`), an existing API token. No token on argv. `wheeld`'s operator-token file works directly.
- If `WHEEL_TOKEN_FILE` is set and no operator token file is given, the command refuses (exit 3) before any request.
- Exit codes follow the CLI: 3 denied, 4 not found, 1 other.

## 8. Security (for adversary)

### 8.1 Provenance and integrity
- Pin: SHA-256 of the archive, supplied by the operator. A mismatch stores nothing.
- Fetch: https only, through the existing SSRF policy (resolve once, pin the IP, re-check each redirect), with size and
  time limits. The fetching process holds host secrets, so it parses nothing before the hash matches.
- Unpack: refuse links, devices, absolute and `..` paths, setuid/setgid bits, duplicate entries, and totals over the
  size and file-count caps. Unpack to a temp dir, then rename.
- The host records a per-file digest list at unpack. The engine **re-verifies it at every load**, and refuses files
  writable by itself where uid separation exists.
- No signatures in v1 (Q8): the operator choosing the hash is the trust decision.

### 8.2 What an installed extension can reach
It gets exactly what an agent of a built-in provider gets, and no more:
- spawned only through `child_command` (`env_clear` plus the allowlist), same process group, same profile, same
  per-node config and credential directory, same idle parking and budget handling;
- the node's own token, so only that node's wires;
- network as any agent has it;
- vault values only over wires from **that node**, under task 31's read/inject modes;
- no engine secret, vault key, host socket or other project.

Honest limits, to state in the UI and docs:
- **The sandbox boundary today is the project.** Until task 26's profiles land, a child can read what the project uid
  can read, including sibling nodes' credential dirs. An installed provider is as exposed, and as dangerous, as a
  prompt-injected agent. On wheeld without uid separation it can reach the operator's files, and could modify installed
  files between loads (the load-time digest check detects this; it does not prevent it).
- It receives the credentials and the conversation of every agent that uses it. Enabling it trusts it with them.
- The engine believes its ACP events, so it can **misreport usage and turn completion**. Both budget limits are
  advisory for installed providers: `spend_delta` takes the reported turn count when there is one. M2 should count one
  turn per `result` for installed providers and ignore their figure. Events still pass the F008 session-id check.
- Its output is untrusted text: transcripts, logs and envelopes are escaped and redacted as for any harness.

### 8.3 Credential keys and vault rules
- A provider's keys join the credential set, so fallback withholding, ambiguity, auth detection and redaction apply.
- One key has one owning provider. A manifest cannot claim a built-in's key, so it cannot make itself the recipient of
  "the Claude credential" by declaring it. A `read` wire still gives an agent every key in that vault, as today.
- Reserved names and "one name, one source" are unchanged; provider config-dir variables join the engine-set names. A
  stored vault key that now collides is skipped at spawn and named in the inspector (task 31 §2.2).
- Disabling a provider removes its keys from the set: they become ordinary vault keys. Nothing is deleted.
- A provider's credential reaches a node only through its own wires. The builder, workspaces and tool fills never read
  a provider's key.

### 8.4 Invariants
One process and one stdin writer per agent (the driver contract, unchanged); idle parking resumes with the full
credential environment (the registry resolves the same spec at every spawn); envelope escaping is applied by the engine
before the driver; secrets and prompts never on argv (manifest args are fixed strings); deny-by-default wires are
untouched.

**Resume across versions:** the session records `provider@sha256`. If it differs at resume, the engine tries the resume;
a failure is surfaced on the agent. Context is never discarded silently (Q9).

### 8.5 Security tests (QA assigns IDs)
Wrong hash stores nothing; each unpack refusal; tampered installed file is not loaded; reserved and claimed names
refused; node token gets 404 on every extension route and exit 3 from the CLI; admin cannot enable a non-installed
hash; the extension child's env equals the built-in child's env shape (no engine variables); no install script runs.

## 9. Rollback and flags (task 28)

- One flag, `installed_extensions`: `apply: Restart`, `stage: off`, covering §7 routes and CLI and the
  `WHEEL_EXTENSIONS` load. Off: routes absent, the variable ignored, registry equal to the built-ins, child argv and
  env identical to before. `WHEEL_FLAGS=-installed_extensions` is the kill switch.
- M0 is a refactor and is not flagged.
- Integrity checks, reserved names and authorization are security controls and are **not** flaggable.
- Disable is the per-project rollback; it deletes nothing.
- **Binary rollback:** an engine with the closed enum cannot load a board holding an unknown `harness` value. So M1
  (tolerant loading) ships in a release **before** anything can create such a value, and that release is the documented
  rollback floor. `rm` of an installed hash is refused while enabled, so a rollback target stays on disk.

## 10. Milestones

| | Content | Owners |
|---|---|---|
| M0 | Needs task 30 M0 merged. Provider registry; Claude and Codex as built-ins through it; `DriverRegistry` folded in; `ProviderAuth`; no wire, schema or argv change. Golden tests: argv, env and driver choice per feature set are identical. | sdk-core, sdk-harness, sdk-runtime |
| M1 | `harness` becomes a validated string; tolerant loading and `409`/`400`; registry-derived name sets; `providers` in primitives; web reads the list; validate route (task 30 M3). Release boundary. | sdk-core, sdk-runtime, web, api |
| M2 | Manifest types, verifying loader, generic ACP provider, `WHEEL_EXTENSIONS`, behind the flag. Tested with a fake ACP agent from a local directory. | sdk-core, sdk-extensions, sdk-harness, sdk-runtime |
| M3 | Host store and fetch, API routes, CLI, web. | sdk-runtime, api, sdk-extensions, web |

Every milestone: adversary and QA review, coverage at least 90 % per touched crate.

## 11. Open questions, with recommendations

| | Question | Recommendation |
|---|---|---|
| Q1 | May runtime-installed extensions exist at all, against task 30's "reviewed build only"? | Yes, out of process only. (Morgan) |
| Q2 | Script languages from manifests? | Later; reserve the key. |
| Q3 | Where does `HarnessDriver` live so one registry can hold it? | Move the contract into wheel-core. (sdk-core, sdk-harness) |
| Q4 | Providers that need a custom base URL? | Built into the extension's own files or args, visible in `show`. Do not allow routing variables in `env`. |
| Q5 | Auth probe? | None in v1: authenticated means the required key is present; an ACP auth error maps to `needs_auth`. |
| Q6 | A listed extension fails verification: stop the engine or skip it? | Skip and report. |
| Q7 | Per-node choice of a provider's agent? | Not in v1. |
| Q8 | Signatures? | Not in v1; hash pinning by the operator. |
| Q9 | Resume after the provider's version changes? | Try, and surface a failure. |
| Q10 | Wait for task 26 profiles before shipping installed providers on a shared host? | Do not block: only the deployment operator can install, and the flag is off. State the limit. Morgan may prefer to wait. |
