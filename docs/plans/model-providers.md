# Task 32: extension-loaded model providers

Primary editor: sdk-extensions. Status: **draft for adversary review. No code.**
Base: `main` 9da695c. Builds on task 30 (`sdk/script-languages-plan` fa5f2bd, `sdk-core/t30-m0` c3f3f75,
`sdk-runtime/t30-m0` a973422), task 31 (`sdk/vault-broker-plan` 0f26981) and task 28 (`sdk/releases-flags-plan`).

§4 is sdk-core's text, as sent. §6 (built-ins), the load-order and storage parts of §5 and §7, and the API parts of §7
belong to sdk-harness, sdk-runtime and api. Those are drafted here from the code; **their own text has not been received
yet** and replaces the draft when it arrives.

## 1. Goals and non-goals

Goals:
1. A model-provider registry in the engine. Each provider carries its own registry of agent adapters. It replaces the
   closed `Harness` enum and the fixed `AcpAdapter` list.
2. Extensions contribute providers, loaded when the engine loads its components. More generally (Morgan, via PM):
   extensions can change how the engine works without changing engine code, including its codecs, dialers and
   listeners (§3.3), without native code in the engine.
3. The host operator can fetch extensions, and a project admin can enable or disable them, through the API and the
   `wheel` CLI.
4. Claude and Codex are built-in providers in the same registry, with no behaviour change.

Non-goals (v1):
- **Native** third-party code in the engine: no `dlopen`. (Sandboxed WASM for codecs is in scope, §3.3.)
- Extensions overriding a security control: envelope framing and escaping, wire enforcement, auth, redaction,
  sandbox profiles, SSRF policy. "Change the way the engine works" stops there.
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
| Form | Rust crate linked into an engine binary | Manifest plus artifacts, each pinned by SHA-256 |
| Arrives by | Reviewed image build | Host operator fetch, at runtime |
| Trust | Engine code | **Untrusted**: the same as agent-run code |
| May register | Agents, programs, codecs, listeners, dialers, providers | Providers (M2), codecs (M4), dialers and listeners (M5) |
| Runs | In process, natively | Child process, or (codecs only) a WASM sandbox inside the engine |

**This amends task 30's M0 statement** that there is no loading at runtime and that all extension code carries engine
trust. It stays true for **native** code. An installed extension is data that the engine reads, files that a child
process executes, and WASM codec modules that run with no capabilities. Morgan should confirm the amendment (Q1).

### 3.2 Manifest and artifacts

The types are sdk-core's (§4.3): a manifest, pinned by its own SHA-256, that pins each artifact by SHA-256 and size.

```json
{
  "manifest_version": 1,
  "id": "acme-models",
  "version": "1.2.0",
  "artifacts": [{
    "platform": "linux-x86_64",
    "url": "https://example.com/acme-1.2.0-linux-x86_64.tar.gz",
    "sha256": "<hex>",
    "size": 1048576,
    "entrypoint": "bin/acme-acp"
  }],
  "providers": [{
    "id": "acme",
    "label": "Acme",
    "credential_keys": [{ "env": "ACME_API_KEY", "kind": "api_key" }],
    "engine_env": ["ACME_HOME"],
    "probe": { "args": ["--auth-status"], "timeout_secs": 10 },
    "models": [{ "id": "acme-large", "label": "Acme Large" }]
  }]
}
```

An artifact is a self-contained archive: dependencies are bundled and **nothing is installed or run at fetch time**
(no npm install, no lifecycle scripts). `entrypoint` is a relative path inside it; no `..`, no absolute path, not a
link. The protocol is ACP in v1: `ClaudeDriver`'s stream-json parser is Claude-specific, and one protocol means one
parser to harden.

**The loader and drivers need more than §4.3 carries today** (to agree with sdk-core):
- per provider, its agent adapters (goal 1): `agents: [{ id, protocol, args }]` and `default_agent`;
- which `engine_env` name receives the node's config directory;
- how an interpreted adapter is run (`runtime: node` or `binary`), if not by the entrypoint's shebang;
- the `languages`, `codecs`, `dialers` and `listeners` keys of §3.3, since unknown fields are refused.

### 3.3 Codecs, dialers, listeners, programs

**First, a gap on main: the engine does not consult these seams yet.** No production code path asks the registry for
a codec, dialer or listener; they are registered and listed by `/v1/primitives`, nothing more. Endpoint ingress uses
axum directly and the tool executor makes its own requests. An extension that registered one today would change
nothing. Each seam therefore needs two things: an engine call site that resolves it by name, and a way to supply it.
The call sites are the larger part, and the only part that changes engine code (once).

**Selection.** Task 30 makes a duplicate name a startup error, so an extension cannot silently replace a built-in. It
adds a name, and configuration picks it (an endpoint's codec, an extension node's listener). Built-ins stay the default.

**Fixed, not a seam:** the `agent-prompt` envelope (`EngineCodes`) and its escaping. It is what stops message bodies
forging attribution. An extension codec applies to bytes at the edges, before the engine builds the envelope or after,
never in place of it.

Options weighed:

| | (a) Out-of-process component over a socket | (b) WASM (wasmtime component model) | (c) Native, operator-only tier |
|---|---|---|---|
| Containment | Process plus the sandbox profile; same bounds as an agent child | Memory-safe sandbox; only imported capabilities | None: a fault or malice is full engine compromise, vault key included |
| Cost per call | IPC and a serialisation; fine for connections, poor per small transform | Near native; instantiation cheap after compile | Native |
| Lifecycle | Spawn, health, restart, stop; holds memory while idle | A function call | Load only; unloading is unsafe |
| Fits | Anything with a long-lived connection or an existing node/python library | Pure byte transforms | Everything |
| Price | Protocol and supervisor to build | wasmtime: a large dependency (compile time, binary size, `qa:deps-budget`) | Rust has no stable ABI, so plugins must match the exact build |

**(c) is rejected for every seam.** The reviewed, statically linked extension of task 30 already is the native tier. A
runtime-loaded dylib adds ABI breakage and removes the review, for no capability the build lacks.

| Seam | Choice | Why |
|---|---|---|
| Codec | **(b) WASM** | `PacketCodec` is a synchronous pure transform. A module with **no imports** (no WASI, clock, files or network) cannot leak or reach anything. IPC per packet and a process per codec would buy nothing. |
| Dialer | **(a) component** | It needs sockets, TLS and usually a vendor library. In a child these exist already under one sandbox model. |
| Listener | **(a) component** | Same, and it is long-lived with its own state and reconnect logic. |
| Program (script language) | Already (a) | Task 30's data-only registration, expressible in a manifest (`languages`), R1 to R5 applying (Q2). |

**Why not WASM for dialers and listeners.** It would be tighter: the host could grant only named destinations, and the
engine's SSRF policy could apply to every connect. Against it: the useful connectors (chat, queue, vendor SDKs) are
node or python libraries that do not build to WASM components, and async sockets plus TLS in a component is the least
mature part of that stack (to be checked by a spike before M5, not assumed). If the spike shows otherwise, the same
manifest entry gains `"runtime": "wasm"` for them; the frame protocol below does not change.

**Codec rules (M4).** Exports `encode` and `decode` over bytes. Each call has a fuel or epoch deadline, a memory cap
and an output size cap (the §3c message and value limits). A trap or overrun fails that packet visibly; it never
falls back to another codec or passes bytes through. `decode` cannot set `from`: the engine assigns it, as the trait
already requires. Output is untrusted and goes through the normal envelope escaping.

**Dialer and listener rules (M5).**
- A component is a child started through `child_command` under its own profile, speaking length-prefixed frames
  (`dial`, `accept`, `data`, `close`, `error`) on a descriptor it inherits. No port and no engine token.
- The engine adapts that channel to `SocketDialer` / `SocketListener`. One process per (project, component),
  started on first use, restarted with backoff, stopped with the engine. A listener cannot idle-park, so each one is
  a standing cost; cap them per project.
- A listener attaches to an **extension node**, which already exists and may only `send` to agents. So the board
  shows and limits where its input can go. The engine sets the sender; a frame cannot claim to be a user or agent.
- A component opens its own connections, so **the engine's SSRF policy does not cover it.** It has a child's network
  reach. This is stated at enable time.
- Public inbound traffic still arrives only through engine ingress; a component does not get a listening port that the
  internet can reach. In v1 a listener either connects out (long poll, websocket client) or is handed ingress requests
  by the engine.
- Credentials: an extension node may not wire to a vault today. Adding `extension → vault (read, inject only)` is a
  matrix change that needs its own security review (Q11).

## 4. Provider identity, registry, manifest, schema, credential names (sdk-core)

### 4.1 ProviderId replaces Harness
- `ProviderId` in wheel-board: a string newtype, `^[a-z][a-z0-9-]{0,62}$`. Field stays `AgentConfig.harness`, default
  "claude"; "claude"/"codex" serialize as today, so no data migration.
- Deserialize: refuse a malformed id; CARRY a well-formed unknown one. Recommended because a stored config that fails to
  parse drops the node from the board (row_to_node), so disabling or losing an extension would hide its agents.
- Carried is not runnable: create, update, apply/import and start refuse an unresolved provider by name. Never fall back
  to another provider. `Extensions::agent_for_source_kind` falls back to the default agent, so provider lookup must not
  use it.
- Rollback: a binary with the closed enum cannot parse a third id and hides that node. Nothing widens, but it needs the
  same release note / rollback floor treatment as inject wires.

### 4.2 Registry (no fork of task 30)
- New kind "provider" in wheel_core::Extensions: `register_provider(id, Arc<dyn Provider>)`, `provider(id)`,
  `provider_names()`; same claim/Duplicate/freeze rules. No default provider.
- wheel-core holds only the trait: `id()` and data (credential names, engine env names). Driver, probe and auth
  behaviour stay in the harness crates (sdk-harness/runtime to specify). Built-ins register claude and codex first, so
  an extension cannot take those ids.
- Gap in 7444de1d: `Registration` is a `fn` pointer and cannot capture a loaded manifest. Recommend widening `install`
  to `impl FnOnce(&mut Extensions)` (fn pointers still work). Small change, mine.
- A registry failure is sticky and stops startup: right for compiled-in crates, wrong for fetched ones. The loader
  validates each manifest and checks for an id clash BEFORE registering; a bad extension is skipped and reported.
- The registry is frozen at boot, so enable/disable takes effect at the next engine start.
- Dependency: 7444de1d is not on main yet (only the t30-m0 branches). T32 code waits for it.

### 4.3 Manifest types (wheel-board, deny_unknown_fields, data only)
- ExtensionManifest { manifest_version: u32, id: ExtensionId (same grammar), version: semver string,
  artifacts: [Artifact { platform, url, sha256, size, entrypoint }], providers: [ProviderManifest] }
- ProviderManifest { id: ProviderId, label, credential_keys: [{ env, kind: CredentialKind }], engine_env: [String],
  probe: { args: [String], timeout_secs }, models: [{ id, label }] }
- sha256 pins: the enable record stores { id, version, manifest_sha256, enabled }; each artifact is checked against its
  sha at fetch and again before exec. probe is argv for the pinned entrypoint, never a shell string. A manifest never
  holds a value.
- Artifacts receive an agent's credentials, so they run as the node uid, never as the engine. Enable shows the declared
  credential names.

### 4.4 Schema and back-compat
- node.json: `harness` goes from enum to patterned string (web types become `string`; the UI lists providers from engine
  info, extending EngineInfo.harnesses). Export ExtensionManifest too.
- Board files and wheel.toml: existing files unchanged. apply's `validate_with_harnesses` takes the target engine's
  provider ids and keeps refusing unknown ones. A board file never names a URL or triggers a fetch or enable.

### 4.5 Credential names and task 31 checks
- One-name-one-source is keyed on the effective env name, so it needs no provider knowledge. Two providers may declare
  the same credential name.
- At manifest load, refuse: a credential name that fails valid_env_name or is reserved; CLAUDE_OAUTH_SESSION (the
  session conversion stays built-in and claude-only); an engine_env name equal to any provider's credential name
  (otherwise one extension could reserve ANTHROPIC_API_KEY and break claude).
- engine_env names of enabled providers join the reserved set. This is how T31's "what the engine sets is reserved"
  holds for code the source scan cannot see. A stored key that becomes reserved is skipped at spawn and reported in
  skipped_env (reason reserved).
- The static `is_credential_key` and `reserved_env_name` become a names set (built-ins plus enabled providers) passed
  explicitly into the kernel functions, not a global. Fallback splitting uses the union; auth detection uses the agent's
  own provider's names.

### 4.6 sdk-core's open questions, with recommendations
a. Unknown id: carry and refuse to run (above).
b. Hot enable without restart: no in v1.
c. Where the enable record lives: a kernel table per project (mine), artifacts cached on the host by sha256. Needs
   api/host agreement.
d. Provider base URLs: not from a vault (routing names are reserved) and not in v1; if needed later, a typed
   node/manifest field.
e. Moving claude/codex token classification (kernel auth.rs matches on Harness) behind the trait: keep the built-in
   match keyed on id first, move in a second step.

## 5. Loading path (task 30 generalised)

One path, extending `wheel_engine::EngineBuilder`:

1. `EngineBuilder::default()` installs the standard extensions, which now include providers `claude` and `codex`.
2. A compiled binary adds its own `.extension(name, register)`, unchanged from task 30.
3. New: `run()` reads `WHEEL_EXTENSIONS` (the enabled list, `id@manifest_sha256` pairs) and `WHEEL_EXTENSIONS_DIR`, verifies
   each extension (§8.1), validates its manifest and id clashes first (§4.2), then installs it through the same
   `Extensions::install`, in id order.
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

- Host store: `<host data>/extensions/<id>/<manifest_sha256>/`, owned by the host (root in process mode), directories and
  files not writable by any project uid, mounted read-only in docker mode. Two versions can coexist.
- `POST /host/v1/extensions {url | upload, sha256}`, `GET /host/v1/extensions`, `DELETE /host/v1/extensions/{id}/{manifest_sha256}`
  (409 while any project enables it).
- `PUT /host/v1/projects/{id}` carries the project's enabled list; the host refuses entries it does not hold and sets
  `WHEEL_EXTENSIONS` in the spawn contract. The API stores the list in Postgres with an audit row
  (`actor, project, id, manifest_sha256, action, ts`). sdk-core proposes a kernel table per project for the enable
  record instead (§4.6 c); api and sdk-runtime to settle it.
- Public API: `GET|POST|DELETE /v1/admin/extensions`, `GET /v1/projects/:id/extensions`,
  `PUT|DELETE /v1/projects/:id/extensions/:extension {manifest_sha256}`. The response says running and saved state, as flags do.
- Disabling a provider that agents use is allowed, and the response lists those agents. They stop being startable
  after the restart.

### 7.3 CLI

```
wheel extension ls [--project <id>]
wheel extension show <id>[@<sha256>]          manifest and file list, for review before enabling
wheel extension fetch <manifest url> --sha256 <hex>
wheel extension enable  <id>@<sha256> --project <id>
wheel extension disable <id> --project <id>
wheel extension rm <id>@<sha256>
```

- `--sha256` is required. The CLI never trusts a hash served next to the download, and prints what was stored.
- These are **operator commands** and must never use the node token. Today `Engine::from_env` always reads
  `WHEEL_TOKEN_FILE`; `extension` takes its own path: `--api-url` (or `WHEEL_API_URL`) and `--token-file` (or
  `WHEEL_API_TOKEN_FILE`), an existing API token. No token on argv. `wheeld`'s operator-token file works directly.
- If `WHEEL_TOKEN_FILE` is set and no operator token file is given, the command refuses (exit 3) before any request.
- Exit codes follow the CLI: 3 denied, 4 not found, 1 other.

## 8. Security (for adversary)

### 8.1 Provenance and integrity
- Pin: SHA-256 of the manifest, supplied by the operator; the manifest pins each artifact's SHA-256 and size. Any
  mismatch stores nothing. Artifacts are checked again before exec.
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

**Codec modules and connector components** (§3.3) add to the review: a WASM module is instantiated with an empty
import set and refused otherwise; wasmtime itself becomes trusted code parsing untrusted input; limits are tested
with looping, allocating and oversized modules. A connector's frames are untrusted input to the engine (bounded
length, no sender or wire fields), and its network reach is a child's, outside SSRF policy.

### 8.3 Credential keys and vault rules
- The rules are §4.5. A provider's names join the credential set, so fallback withholding, auth detection and redaction
  apply.
- Two providers may declare the same name, including `ANTHROPIC_API_KEY`. Declaring grants nothing: values still arrive
  only over the node's own wires. But wiring a Claude vault to an installed provider's agent hands that code the Claude
  key, so enable must show the declared names and the inspector the provider.
- Disabling a provider removes its keys from the set: they become ordinary vault keys. Nothing is deleted.
- A provider's credential reaches a node only through its own wires. The builder stays on Claude.

### 8.4 Invariants
One process and one stdin writer per agent (the driver contract, unchanged); idle parking resumes with the full
credential environment (the registry resolves the same spec at every spawn); envelope escaping is applied by the engine
before the driver; secrets and prompts never on argv (manifest args are fixed strings); deny-by-default wires are
untouched.

**Resume across versions:** the session records the provider id and manifest hash. If it differs at resume, the engine tries the resume;
a failure is surfaced on the agent. Context is never discarded silently (Q9).

### 8.5 Security tests (QA assigns IDs)
Wrong manifest or artifact hash stores nothing; each unpack refusal; tampered installed file is not loaded; reserved names and claimed
provider ids refused; node token gets 404 on every extension route and exit 3 from the CLI; admin cannot enable a non-installed
hash; the extension child's env equals the built-in child's env shape (no engine variables); no install script runs.

## 9. Rollback and flags (task 28)

- One flag, `installed_extensions`: `apply: Restart`, `stage: off`, covering §7 routes and CLI and the
  `WHEEL_EXTENSIONS` load. Off: routes absent, the variable ignored, registry equal to the built-ins, child argv and
  env identical to before. `WHEEL_FLAGS=-installed_extensions` is the kill switch.
- M0 is a refactor and is not flagged.
- Integrity checks, reserved names and authorization are security controls and are **not** flaggable.
- Disable is the per-project rollback; it deletes nothing.
- **Binary rollback:** an engine with the closed enum cannot parse an unknown `harness` value and hides that node (§4.1). So M1
  (tolerant loading) ships in a release **before** anything can create such a value, and that release is the documented
  rollback floor. `rm` of an installed hash is refused while enabled, so a rollback target stays on disk.

## 10. Milestones

| | Content | Owners |
|---|---|---|
| M0 | Needs task 30 M0 merged. Provider registry; Claude and Codex as built-ins through it; `DriverRegistry` folded in; auth still matched by built-in id (§4.6 e); no wire, schema or argv change. Golden tests: argv, env and driver choice per feature set are identical. | sdk-core, sdk-harness, sdk-runtime |
| M1 | `harness` becomes a validated string; tolerant loading and `409`/`400`; registry-derived name sets; `providers` in primitives; web reads the list; validate route (task 30 M3). Release boundary. | sdk-core, sdk-runtime, web, api |
| M2 | Manifest types, verifying loader, generic ACP provider, `WHEEL_EXTENSIONS`, behind the flag. Tested with a fake ACP agent from a local directory. | sdk-core, sdk-extensions, sdk-harness, sdk-runtime |
| M3 | Host store and fetch, API routes, CLI, web. | sdk-runtime, api, sdk-extensions, web |
| M4 | Engine call sites resolve codecs by name; WASM codec host with the §3.3 limits. | sdk-core, sdk-runtime, sdk-extensions |
| M5 | WASM-socket spike; call sites for dialers and listeners; component supervisor and frame protocol. | sdk-runtime, sdk-extensions, sdk-core |

Every milestone: adversary and QA review, coverage at least 90 % per touched crate.

## 11. Open questions, with recommendations

| | Question | Recommendation |
|---|---|---|
| Q1 | May runtime-installed extensions exist at all, against task 30's "reviewed build only"? | Yes: child processes and capability-free WASM, never native. (Morgan) |
| Q2 | Script languages from manifests? | Later; reserve the key. |
| Q3 | wheel-core holds provider data only (§4.2). Where do drivers live, and how does a compiled extension supply one? | A driver table in the harness crates, built once from the same frozen registry. (sdk-harness, sdk-runtime) |
| Q4 | Providers that need a custom base URL? | Built into the extension's own files or args, visible in `show`. No routing variables from vaults or manifests (§4.6 d). |
| Q5 | Auth probe? | As §4.3 declares it: fixed argv on the pinned entrypoint, run under the agent's own profile; an ACP auth error also maps to `needs_auth`. |
| Q6 | A listed extension fails verification: stop the engine or skip it? | Skip and report. |
| Q7 | Per-node choice of a provider's agent? | Not in v1. |
| Q8 | Signatures? | Not in v1; hash pinning by the operator. |
| Q9 | Resume after the provider's version changes? | Try, and surface a failure. |
| Q10 | Wait for task 26 profiles before shipping installed providers on a shared host? | Do not block: only the deployment operator can install, and the flag is off. State the limit. Morgan may prefer to wait. |
| Q11 | May an extension node read a vault (`inject` only), so a listener or dialer can authenticate? | Yes, after its own security review; without it M5 connectors are of little use. (PM owns the matrix) |
| Q12 | Accept wasmtime as an engine dependency? | Yes, behind a Cargo feature, decided with a measured build cost before M4. |
| Q13 | Which engine paths should go through these seams first? | Endpoint payload codec, then an extension node's listener. Morgan's use case should pick; none is named yet. |
