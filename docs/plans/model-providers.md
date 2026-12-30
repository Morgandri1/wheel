# Task 32: extension-loaded model providers

Primary editor: sdk-extensions. Status: **adversary reviewed c9cf204 with no objection to the shape; conditions C1-C10
(§8.7) are requirements (accepted by PM). No code.**
Base: `main` 9da695c. Builds on task 30 (`sdk/script-languages-plan` fa5f2bd, `sdk-core/t30-m0` c3f3f75,
`sdk-runtime/t30-m0` a973422), task 31 (`sdk/vault-broker-plan` 0f26981) and task 28 (`sdk/releases-flags-plan`).

§4 is sdk-core's text with its later changes, and §6.1 to §6.4 are sdk-harness's; both carry sdk's rulings (§6.5),
edited into the text. §6.0 and §6.5 are the editor's. The
load-order and storage parts of §5 and §7, and the API parts of §7, belong to sdk-runtime and api. Those are drafted
here from the code; **their own text has not been received yet** and replaces the draft when it arrives.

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
- Extension OAuth or device-code login flows. Installed providers authenticate with a key from a vault only (§6).
- A marketplace, search, automatic updates, or signature infrastructure.
- Long-running extension services. A provider runs only as an agent's child.

5. **Extensions contribute Script-node languages, ahead of the other seams** (Morgan, Q13, §3.4).

**Acceptance criterion: hot-swappable.** The host can swap a project's set of installed extensions with **one restart of
that project's engine and no change to engine code** (the same binary). Nothing is loaded into or unloaded from a
running engine. It holds for providers at M2 and M3, and for codecs, dialers and listeners as M4 and M5 make them
installable. Compiled extensions still need a build. Tests:
- `EXT-SWAP-1` (M2, engine): start with a fake ACP provider X; restart the same binary on the same data dir with
  provider Y instead. Y is usable; X's agent is kept and refuses with `409 provider_unavailable` naming X; the board is
  unchanged; a built-in agent resumes its session. Swapping back restores X.
- `EXT-SWAP-2` (M3, host): disable X and enable Y through the API and CLI. The host restarts that project's engine
  exactly once for the swap, the engine binary's hash is unchanged, other projects are not restarted, and an idle
  built-in agent resumes the same session id.

(Names are placeholders until QA assigns IDs.)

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
| Arrives by | Reviewed image build | Fetched by the host operator at any time; **loaded only at engine start** |
| Trust | Engine code | **Untrusted**: the same as agent-run code |
| May register | Agents, programs, codecs, listeners, dialers, providers | Languages and providers (M2), codecs (M4), dialers and listeners (M5) |
| Runs | In process, natively | Child process, or (codecs only) a WASM sandbox inside the engine |

**Task 30 M0's "no runtime loading" stands** (PM ruling on Q1): extensions are loaded at engine start and at no other
time. What this plan adds is that the set read at start can include host-fetched, out-of-process extensions, so changing
it takes a restart of the engine rather than a new build. Task 30's statement that all extension code carries engine
trust holds for native code; an installed extension is data the engine reads, files a child process executes, and WASM
codec modules with no capabilities.

### 3.2 Manifest and artifacts

The types are sdk-core's (§4.3): a manifest, pinned by its own SHA-256, that pins each artifact by SHA-256 and size.

```json
{
  "manifest_version": 1,
  "id": "acme-models",
  "version": "1.2.0",
  "artifacts": [{
    "platform": "x86_64-unknown-linux-gnu",
    "url": "https://example.com/acme-1.2.0-x86_64-unknown-linux-gnu.tar.gz",
    "sha256": "<hex>",
    "size": 1048576,
    "runtime": "binary",
    "entrypoint": "bin/acme-acp"
  }],
  "providers": [{
    "id": "acme",
    "label": "Acme",
    "default_agent": "default",
    "agents": [{ "id": "default", "protocol": "acp", "args": [] }],
    "config_dir_env": "ACME_HOME",
    "credential_keys": [{ "env": "ACME_API_KEY", "kind": "api_key" }],
    "engine_env": ["ACME_TRACE"],
    "models": [{ "id": "acme-large", "label": "Acme Large" }]
  }]
}
```

An artifact is a self-contained archive: dependencies are bundled and **nothing is installed or run at fetch time**
(no npm install, no lifecycle scripts). `entrypoint` is a relative path inside it; no `..`, no absolute path, not a
link. The protocol is ACP in v1: `ClaudeDriver`'s stream-json parser is Claude-specific, and one protocol means one
parser to harden.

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
| Program (script language) | **(a) or (b)**, author's choice (§3.4) | Task 30's data-only registration, expressed in a manifest (`languages`), R1 to R7 applying. |

**Why not WASM for dialers and listeners.** It would be tighter: the host could grant only named destinations, and the
engine's SSRF policy could apply to every connect. Against it: the useful connectors (chat, queue, vendor SDKs) are
node or python libraries that do not build to WASM components, and async sockets plus TLS in a component is the least
mature part of that stack (to be checked by a spike before M5, not assumed). If the spike shows otherwise, the same
manifest entry gains `"runtime": "wasm"` for them; the frame protocol below does not change.

**Until its milestone, each seam is built-in only** (plus compiled extensions). That is a stage, not the end state:

| Seam | Fetched supply from | Revisit, and what would change the choice |
|---|---|---|
| Codec | M4, WASM | At the M4 start: if the measured wasmtime cost is unacceptable (Q12), use an out-of-process component on the M5 protocol instead, and move codecs to M5. If a codec needs network, files or a native library, it is not a pure transform and becomes a component. |
| Dialer | M5, component | At the M5 spike: if WASM components can do TLS clients with per-destination grants and the wanted connectors build to them, use WASM, which would bring connects under engine SSRF policy. |
| Listener | M5, component | The same spike for long-lived connections. If it passes for dialers only, listeners stay components. If a use case needs the component to own a public port, that is a change to the ingress contract and a new plan. |
| Program | M2, manifest `languages` (§3.4); call sites in M1a | Settled by Q13: programs come first. |
| Native (any seam) | Never at runtime | Only if a measured need cannot be met by (a) or (b) **and** cannot wait for an image build. It would need its own plan and adversary review. |

M4 and M5 start when M3 has shipped **and** a use case names the seam (Q13). If PM wants them without a use case, the
order above stands.

**Codec rules (M4).** Exports `encode` and `decode` over bytes. Each call has a fuel or epoch deadline, a memory cap
and an output size cap (the §3c message and value limits). A trap or overrun fails that packet visibly; it never
falls back to another codec or passes bytes through. `decode` cannot set `from`: the engine assigns it, as the trait
already requires. Output is untrusted and goes through the normal envelope escaping.
- **Order (adversary C9).** Endpoint bearer auth, rate limits and size caps are decided on the **raw** request before
  any extension codec runs. The codec never sees the `Authorization` header. It cannot change the endpoint, the method
  or the target node. Exact-match redaction runs on engine-side text after `decode`.
- wasmtime sits behind a Cargo feature, at a pinned version, with a CVE watch. It runs inside the engine process, which
  holds the vault key: a wasmtime escape is full compromise of that project's engine.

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
- **Tool and MCP calls (adversary C10).** If a tool executor or MCP http call site resolves an extension dialer, that
  component receives every resolved vault fill (bearer headers included) of those calls, outside the SSRF policy. The UI
  says so. An admin chooses the dialer per tool node; never an agent, never a manifest default. The default stays
  built-in.
- Public inbound traffic still arrives only through engine ingress; a component does not get a listening port that the
  internet can reach. In v1 a listener either connects out (long poll, websocket client) or is handed ingress requests
  by the engine.
- Credentials: an extension node may not wire to a vault today. Adding `extension → vault (read, inject only)` is a
  matrix change that needs its own adversary review when it is proposed (Q11).

### 3.4 Programs: Script-node languages (first seam after providers' registry)

Morgan (Q13): "I'd like to (personally) build an extension that implements the wheel interpreter, which can either run
within the extension code or be built as a CLI tool like python3 and node."

**Seam: task 30, generalised, not forked.** Call sites are task 30's M1 to M3, unchanged: `LanguageCommand` is data, the
engine pins the program and owns the spawn, `ScriptConfig.language` becomes a validated string, the web lists what the
engine reports, and `/v1/board/validate` checks it. A manifest language is one more registration into that registry,
made by the loader at engine start. A duplicate id (built-in or another extension) refuses that extension and reports it.

**Two dependencies that decide when a language can run at all:**
- **No Script node runs on main today.** The gate in `script_routes.rs` refuses a child that shares the engine's uid,
  even with `WHEEL_SCRIPT_EXEC=1`. Task 26 replaces that predicate with a Landlock check. This plan does not open or
  widen the gate, so an extension language runs exactly when python does, with one proposed exception:
- **WASM before task 26's Landlock (Q14: conditionally yes; adversary, accepted by sdk as task 26's plan owner).** The gate exists
  because a same-uid native child can read engine state. Here the native process is the engine's own runner and the
  untrusted code is inside wasmtime. **All** of these are required:
  1. task 26 V1 has landed (engine non-dumpable, so the same uid cannot read its `environ` or memory);
  2. the runner sets `no_new_privs` and a seccomp filter denying `ptrace`, `process_vm_readv`/`writev` and new execs;
  3. fuel or epoch limit, memory cap, no WASI sockets, no env, and only the read-only run-dir preopen;
  4. `WHEEL_SCRIPT_EXEC` is still required;
  5. the gate predicate is "the runtime is the engine's WASM runner with (2) applied", never "the language says wasm".

  Residual: a wasmtime or runner escape is a same-uid process that can read the project's files, node credential dirs
  included. That is the project boundary, as for agents.
- **A script cannot call `wheel` back today.** The runner passes no token and no engine URL, and stdin is closed,
  although the contract says a script runs with a token scoped to its own wires. An orchestration language needs this
  (our reading of "wheel interpreter"; Morgan to correct). M1a implements it for **every** language: a per-run token
  file for the script node, and the engine URL. It is not in task 30's plan, so it is added here and reviewed there.

**Rules for the callback (M1a; a new capability, with its own adversary review there).**
- **The token (adversary L1)** is per run and scoped to the script node's wires. It is revoked when the run ends, on
  timeout and when the process group is killed, and is not reusable by another run. It reaches the run as a 0600 file,
  never on argv or in env; for WASM the file is never inside the preopened dir.
- **Recursion and fan-out (adversary L2).** With a callback a script can `wheel run` itself, or A → B → A, and an
  endpoint → script wire makes that reachable from public ingress. The run token carries a call depth (default limit 4), and a
  project has a cap on concurrent script runs (default 8). They refuse with `script_depth_exceeded` and
  `script_concurrency_exceeded`. Test both.

**Manifest.** `languages` leaves the forward keys and becomes real in M2 (this amends the §4.3 text; sdk-core owns the
type). `runtime` gains `"wasm"`.
**`platform` (sdk ruling):** required; `"any"` for `node` and `wasm`, a platform triple for `binary`.

```json
{
  "manifest_version": 1,
  "id": "wheel-lang",
  "version": "0.1.0",
  "artifacts": [{ "platform": "x86_64-unknown-linux-gnu", "url": "https://…/wheel-lang.tar.gz", "sha256": "<hex>",
                  "size": 1048576, "runtime": "binary", "entrypoint": "bin/wheel-lang" }],
  "languages": [{
    "id": "wheel",
    "label": "Wheel",
    "main_file": "main.wheel",
    "argv_before_file": ["run", "--"],
    "argv_after_file": []
  }]
}
```

`id`, `main_file` (R5) and both argv lists are fixed data; no env (R4), no templating. The argv must end the
interpreter's option parsing at or before the file, so caller args cannot become interpreter options (R2).

**Shape (a): interpreter CLI.** `runtime: binary` or `node`. The pinned path is the artifact's entrypoint inside the
store (for `node`, the engine's pinned node, with the entrypoint as its first argument). R1 holds because the store is
root-owned and unwritable (C1); R3 and R6 apply unchanged, and R7 is the `installed_extensions` flag gating
registration.

**Shape (b): interpreter inside the extension = a WASI module.** An interpreter written in Rust compiles to
`wasm32-wasip1`; the extension ships only the `.wasm`. The engine image gains one runner, `wheel-wasm-run` (wasmtime,
pinned, Cargo feature), which the engine starts as a **child** like any interpreter. That is engine code once, not per
extension. So wasmtime arrives in M2, not M4.

| | WASM in a runner child (chosen) | WASM inside the engine | Out-of-process component on a socket |
|---|---|---|---|
| Isolation | Module sandbox, plus the child's script profile | One layer, in the process holding the vault key, running agent-written scripts | Child profile only |
| Startup | Process start plus module compile per run; measure in M2 | Cheapest | Long-lived, so no per-run cost |
| Fit with one-run-per-call | Same path as (a) | A second execution path | Adds a protocol and state between runs; nothing (a) lacks |

How a run maps, the same for both shapes:

| | (a) CLI | (b) WASM |
|---|---|---|
| stdin | closed, as today | closed |
| args | argv after the fixed lists | WASI argv; `argv[0]` is the language id, then the same lists, file and args |
| env | cleared allowlist; `HOME` a per-run unwritable dir (R3b); no manifest env | only what the runner grants: none from the host by default |
| files | the per-run script dir, under the script profile | that dir preopened **read-only** at guest path `/work`, the script passed as `/work/<main_file>`; nothing else |
| network | as the script profile allows | none |
| exit code | returned as is | `proc_exit` code; a trap is a failed run with one line on stderr |
| output | stdout and stderr, 1,000,000-byte cap each | the same |
| timeout | `timeout_secs` (default 60, max 300), process group killed | the same, plus a memory limit in the runner |
| calling `wheel` back | the `wheel` CLI or HTTP, with the script node's token | a host import, `wheel.call`, served by the runner with that token; the module never sees the token |

`wheel.call` exposes only the `/v1/cli/*` surface, so wire checks are the node's.

**`wheel.call`, v1 ABI (sdk ruling; sdk-runtime implements it in M2).**
`(import "wheel" "call" (req_ptr, req_len, resp_ptr, resp_cap, resp_len_ptr) -> i32)`.
- The request is JSON `{method, path, body}`. `path` must start with `/v1/cli/` (the surface of the `wheel` CLI, gated
  by the run token's wires); anything else is refused.
- The result is the HTTP status, or: `-1` refused before sending (bad path or depth), `-2` the response is larger than
  `resp_cap` (`resp_len_ptr` gets the size needed and the caller retries), `-3` runner error.
- `*resp_len_ptr` is always written.

 Never load a precompiled (`.cwasm`)
module from anywhere a project can write: wasmtime treats it as trusted native code. **There is no compile cache in v1**: it compiles from the `.wasm`
on every run. **Any later compile cache (adversary L3)** lives in a root-owned, project-unwritable dir keyed by the
module's sha256, never in the run or project dir.

**Deliverables.**
- `docs/EXTENSIONS.md` (task 30's authoring note, extended, not a second document): the manifest, both shapes, the run
  mapping above, `wheel.call`, how to pack and compute hashes, how to install and swap, and the limits. Written for an
  outside author who has not read this repository.
- `examples/extensions/greet-cli/` (shape a) and `examples/extensions/greet-wasm/` (shape b): a toy language that prints
  a greeting and sends one `wheel msg`. CI builds, packs, loads and runs both, so the guide cannot rot.
- Owner: sdk-extensions; `examples/` is a new top-level directory (sdk to confirm).

## 4. Provider identity, registry, manifest, schema, credential names (sdk-core)

**Status: draft, owner review pending.**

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
- wheel-core holds only the trait: `id()` and data (credential names, engine env names). Driver and auth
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
  models: [{ id, label }] }, plus the fields below
- sha256 pins: the host's installed set stores { id, version, manifest_sha256 }; each artifact is checked against its
  sha at fetch and again before exec. A manifest never
  holds a value.
- Artifacts receive an agent's credentials, so they run as the agent child, never as the engine. There is no per-node
  uid today: the boundary is the project until task 26 V3 (§8.2). Enable shows the declared
  credential names.

**Agents, per provider**
- ProviderManifest gains `agents: [{ id, protocol: "acp" | "stream-json", args: [String] }]` and `default_agent`.
- `id` uses the ProviderId grammar and is unique within its provider only, so two providers may both have "chat".
  `agents` is non-empty and `default_agent` names one of them.
- The registry of agents lives in the provider's descriptor, not in the Extensions `agent` map, whose names are global
  and which has a default fallback.
- `protocol` is a closed enum. v1 refuses "stream-json" from an installed extension (built-in claude uses it; §3.2 says
  ACP only).
- `args` is argv appended to the entrypoint; no shell, no placeholders.
- v1 runs `default_agent`. Selecting another needs a new AgentConfig field; add it (omitted when unset, unknown ids
  carried and refused like a provider) when a provider really ships two. Recommended, open for Morgan's goal (1).

**Config dir and entrypoint**
- ProviderManifest gains `config_dir_env: String`, required: the one variable the engine sets to the node's private
  config directory. It must pass valid_env_name, differ from every credential name, and not be reserved, except
  CLAUDE_CONFIG_DIR and CODEX_HOME, which mean the same thing. It is reserved for that provider's agents (C3).
- `engine_env` is the OTHER names the provider's code sets or relies on: reserved for that provider's agents only, and
  given no value by the engine (adversary C3).
- Artifact gains `runtime: "node" | "binary"`, required. node: the engine runs its own node with `entrypoint` as the
  script. binary: the engine execs `entrypoint` directly and refuses a file starting `#!`. A shebang never chooses the
  interpreter.

**Forward keys (§3.3)**
- ExtensionManifest gains `languages`, `codecs`, `dialers`, `listeners`: arrays, default empty. (Editor: `languages` is
  implemented in M2 per Q13, §3.4.) v1 refuses a non-empty
  one, naming the key and saying it needs a newer engine. `probe` on a provider is out of v1 (sdk ruling) and is a
  forward key too: present, it is refused the same way. A provider is authenticated only when an accepted credential
  key is wired. Their element types are defined when each milestone lands.
- **(sdk ruling)** `providers` and `languages` both default to empty, and a manifest must have at least one of them
  non-empty.
- Read `manifest_version` before the strict parse, so a v2 manifest on a v1 engine reports the version, not a stray
  unknown field.

### 4.4 Schema and back-compat
- node.json: `harness` goes from enum to patterned string (web types become `string`; the UI lists providers from engine
  info, extending EngineInfo.harnesses). Export ExtensionManifest too.
- Board files and wheel.toml: existing files unchanged. apply's `validate_with_harnesses` takes the target engine's
  provider ids and keeps refusing unknown ones. A board file never names a URL or triggers a fetch or enable.

### 4.5 Credential names and task 31 checks
- One-name-one-source is keyed on the effective env name, so it needs no provider knowledge. Two providers may declare
  the same credential name.
- At manifest load, refuse: a credential name that fails valid_env_name or is reserved; CLAUDE_OAUTH_SESSION or
  CLAUDE_CODE_OAUTH_TOKEN (sdk ruling, §8.3; the session conversion stays built-in and claude-only); an engine_env name equal to any provider's credential name
  (otherwise one extension could reserve ANTHROPIC_API_KEY and break claude).
- **(adversary C3)** A provider's engine_env and config_dir_env names are reserved **for that provider's agents only**,
  never project-wide: otherwise a manifest declaring `GITHUB_TOKEN` or `DATABASE_URL` would deny those vault keys to
  every built-in agent. So the set passed to the kernel is per agent: the built-ins' plus its own provider's. A vault
  `PUT` or wire is judged against the providers of the agents that read that vault. This is how T31's "what the engine sets is reserved"
  holds for code the source scan cannot see. A stored key that becomes reserved is skipped at spawn and reported in
  skipped_env (reason reserved).
- The static `is_credential_key` and `reserved_env_name` become a names set (built-ins plus enabled providers) passed
  explicitly into the kernel functions, not a global. Fallback splitting uses the union; auth detection uses the agent's
  own provider's names.

### 4.6 sdk-core's open questions, with recommendations
a. Unknown id: carry and refuse to run (above).
b. Hot enable without restart: no (ruled, Q1). Enable, disable and revoke take effect at an engine restart.
c. Where the enable record lives (sdk ruling): the host is authoritative. The installed set
   { id, version, manifest_sha256 } is in the host's store (operator); per-project enablement is held by api (Admin) and
   handed to the engine at start through the spawn contract. The engine verifies the manifest against that sha256 and may
   cache what it was handed, but never decides it. There is no kernel enable table.
d. Provider base URLs: not from a vault (routing names are reserved) and not in v1; if needed later, a typed
   node/manifest field.
e. Moving claude/codex token classification (kernel auth.rs matches on Harness) behind the trait: keep the built-in
   match keyed on id first, move in a second step.

## 5. Loading path (task 30 generalised)

**Status: editor's draft; sdk-runtime's section pending.**

One path, extending `wheel_engine::EngineBuilder`:

1. `EngineBuilder::default()` installs the standard extensions, which now include providers `claude` and `codex`.
2. A compiled binary adds its own `.extension(name, register)`, unchanged from task 30.
3. New: `run()` reads `WHEEL_EXTENSIONS` (the enabled list, `id@manifest_sha256@digest_list_sha256`, C1) and `WHEEL_EXTENSIONS_DIR` (on wheeld the store path comes from the root-owned config file instead, §8.1), verifies
   each extension (§8.1), validates its manifest and id clashes first (§4.2), then installs it through the same
   `Extensions::install`, in id order.
4. `freeze()`. Then components are built, and the supervisor takes its drivers **from the same frozen registry** as
   `EngineComponents`.

- A clash or a malformed `WHEEL_EXTENSIONS` value is a startup error.
- **A listed extension that is missing or fails verification is skipped, loudly**, not fatal: its provider's agents
  take the `409 provider_unavailable` path, and `/v1/engine` and the board name the reason. One bad download must not
  take a whole project down (Q6).
- The list is read once, at start. Enable, disable and revoke take effect when the host restarts that project's engine
  through the existing restart path. Changes saved together take **one** restart.
- **A running turn.** Revoke (C7): stopped. Ordinary enable or disable, recommended: the existing drain, so the turn
  finishes and then the engine restarts; no turn is killed (task 28 §2.3a). Queued messages stay queued. Idle and parked
  agents resume their sessions after the restart; an agent whose provider was removed keeps its queue and session record
  and takes the `provider_unavailable` path.
- The embedded wheeld runner and the host's spawn use the same builder.
- `GET /v1/primitives` gains `providers` (id, display name, agents, models, credential key names, source and hash).

## 6. Harness: built-in and fetched providers (sdk-harness)

**Status: draft, owner review pending.**

### 6.0 What a fetched provider is (editor's reconciliation)

sdk-harness's section was written for two forms: compiled-in providers, and an operator's root-owned file
(`/etc/wheel/adapters.toml`) read at boot, with no runtime loading. The confirmed scope adds host fetch and
enable/disable, and seams beyond providers (§3.3). The two fit like this:
- **A fetched provider is its "file-declared provider", as data:** no Rust hooks, vault-only auth, no `fallback_vault`,
  no Claude subscription keys, refused under `ApiKeyOnly`. Plus hash-pinned artifacts that only the host operator fetches.
- The operator file is the local form of the same declaration, for programs the operator installed; fetch and enable
  generalise it. Nothing is ever loaded from board, vault or tenant data.
- "Extension", in §6.1 to §6.4 as in task 30, means code compiled into the engine. Elsewhere this plan says
  "installed extension" for the fetched, data-only kind.

So the harness answer "loadable extensions: no" holds for native and compiled code, not for fetched declarations (Q1).
Base read by sdk-harness: main 9da695c. Longer treatment of the operator file:
`docs/proposals/configurable-adapters.md` (`sdk-harness/adapters-proposal` @ 659b944, local). SDK ruled there: no
tenant-supplied adapters; a manage wire cannot change another agent's adapter; custom adapters refused under ApiKeyOnly.

### 6.1 Claude and Codex as built-ins, zero behaviour change

"Today" depends on the build, and must stay so:
- full (engine, wheeld): default_registry() inserts ClaudeDriver (stream-json), then AcpDriver for claude REPLACES it
  (same map key). So claude and codex both run over ACP.
- harness-claude only: claude over stream-json; codex does not exist.
- The Workflow Builder stays on the direct Claude driver in every build.

A ProviderSpec declares:

| Field | claude (ACP) | claude (stream-json) | codex (ACP) |
|---|---|---|---|
| id | claude | claude | codex |
| program / pinned package | claude-agent-acp, @agentclientprotocol/claude-agent-acp@0.120.1 | claude | codex-acp, @agentclientprotocol/codex-acp@2.18.0 |
| login CLI | claude | claude | codex |
| protocol | ACP v1 | stream-json | ACP v1 |
| config dir env (plus HOME, IS_SANDBOX=1) | CLAUDE_CONFIG_DIR | CLAUDE_CONFIG_DIR | CODEX_HOME |
| recognised credential keys, in priority order (vault.rs credential_detail) | CLAUDE_OAUTH_SESSION, CLAUDE_CODE_OAUTH_TOKEN, ANTHROPIC_API_KEY | same | CODEX_API_KEY (plus the per-node auth.json from the codex_auth flow) |
| login flows | paste-code, setup-token, API key (kernel oauth.rs / auth.rs) | same | stored codex OAuth, API key, CLI login |
| resume | session/load, only if advertised | --resume | session/load |
| interrupt | kill the process group | same | same |
| system prompt | ACP systemPrompt, only if advertised | --append-system-prompt-file | ACP systemPrompt |
| MCP | mcpServers in session/new and load | --mcp-config | mcpServers |
| model | session config option "model" | --model | config option "model" |
| cost | usage_update, USD; resume baseline read from the transcript, trusted only at 0.120.1 | result.total_cost_usd | none reported |
| rate limit | error -32003 or errorKind=rate_limit | text / result markers | -32003, no reset time |
| "not logged in" markers | shared ACP list | Claude CLI's | shared ACP list |

RECOMMEND: split the declaration in two. Data (ids, program, args, env names, keys, markers, pin) and behaviour HOOKS
that are Rust, available only to compiled providers: login flows, credential materialisation, cost baseline, auth probe,
limit parsing. A file-declared provider gets no hooks. Do not turn the cost baseline or the OAuth flows into manifest
options.

Auth probe: do not promise a uniform one. The contract names `claude auth status --json` and `codex login status`, but
GET auth is decided from stored files and vault keys; I found no code running those probes (grep of
agent_routes/auth.rs, not exhaustive). RECOMMEND an optional hook; file providers report "authenticated" only as "an
accepted key is wired".

Acceptance for zero change: stored boards byte-identical ("claude"/"codex" keep their spelling); per built-in and per
build, a snapshot test of program, args, env names and new/load request params taken BEFORE the refactor.

### 6.2 Generalising AcpAdapter (harness/acp.rs:58)

Generic already (keep in one AcpDriver): spawn through child_command (env_clear, F015); Lines transport over our pipes;
initialize / session/new / session/load; mcpServers; one text block per turn; permission answering (allow_once
preferred); session-id-matched updates; TurnComplete from the prompt response; process-group kill.

Claude- or Codex-specific today:
- enum match for program, package, login CLI, config env, harness kind. Becomes data.
- classify_startup_failure: one marker list that is the union of both CLIs'. Becomes per-provider extra markers on a
  small generic set.
- cost.rs: Claude transcript format, version-pinned. A Claude hook.
- model + system prompt sent together on load: found because of codex-acp 2.18.0 (drops the stored prompt if only the
  model changes). Keep it for EVERY provider; it is harmless.
- limit_of: -32003 is the two adapters' convention. Keep generic; errorKind is extra.
- Capabilities: system prompt and model are sent only if advertised, so a provider without systemPrompt silently runs
  with NO board preamble or ctx. RECOMMEND: missing protocol v1 or systemPrompt fails the start as a configuration error
  (session and message kept, no retry loop); missing loadSession starts fresh and says so (today it is not checked);
  missing model option warns. Both built-ins pass (checked at their pins).
- Settings-file env override (Claude): env blocks in settings.json files the agent can write override the process env.
  With the proxy dropped this is not a containment gap (an agent already controls its own process). No generic
  mechanism; note that any FUTURE engine guarantee delivered by env var can be undone this way.
- Plugin downloads (Codex): API-key mode fetches plugins from github.com / chatgpt.com by default;
  features.plugins=false stops it. Not part of a provider declaration and not changed by this task (zero behaviour
  change). Decide separately whether the image should set it.
- Model lists and commands: both return a "model" select in session/new and load, and available_commands_update. Display
  only, after a first session, free text allowed, never validated against. Commands are never passed through (task 18
  allowlist).
- A third adapter has never been run against this code. RECOMMEND extending qa/harness/fake-acp with per-capability
  switches, and calling third-party providers unsupported-but-allowed.

### 6.3 What a provider cannot be trusted to declare; the engine enforces regardless

A declaration says what to launch. It never says what to believe. Items 1-4 and 6, and env_clear in 5, exist today; the
reserved env names (5) and item 7 are requirements the plan must add. No manifest field may turn off:
1. One process per agent, one stdin writer (supervisor), one delivery per turn.
2. Envelope framing and escaping: built by the engine before the driver sees it. For compiled drivers, keep the one-line
   stdin conformance tests (a4313f1d) and require them of any new driver.
3. Event integrity (F008): events only from the child's protocol stdout, matched to the current run and session id;
   content is never parsed as an event. Every new driver runs both conformance assertions in harness/driver.rs.
4. Turn completion only from the protocol response, with the engine's own timeout and kill. A provider's "done" is not
   otherwise trusted.
5. env_clear spawn, per-node config dir (**not** a per-node uid: none exists today, the boundary is the project until
   task 26 V3),  secrets never in argv or logs; reserved env names refused (PATH, HOME,
   IS_SANDBOX, NODE_OPTIONS, LD_*, WHEEL_*).

> Editor's note (sdk ruling): item 5 as sent listed a per-node uid. None exists today; the boundary is the project until
> task 26 V3. The item above is corrected, and nothing in §6.1 to §6.4 may be read as relying on per-node uids.

6. Wire checks on every CLI/MCP call: the capability is the node token, never anything the provider states.
7. Credential rules: Claude subscription credentials (CLAUDE_OAUTH_SESSION, CLAUDE_CODE_OAUTH_TOKEN) never exported to
   or readable by a non-built-in provider (adversary's ruling on task 15); a file provider cannot claim those key names;
   ApiKeyOnly refuses non-built-ins before any token-shape check. Task 31's read/inject wire modes apply on top and
   replace automatic export for wires set to inject.
8. Self-reports are untrusted: cost, usage, limits, model lists. CONSEQUENCE to state in the plan: max_usd cannot be
   enforced for a provider that reports no cost (codex today) or lies. max_turns is engine-counted and is the only hard
   budget. Bound and escape all reported strings.

Also: a provider program runs with the agent's credentials and full tool access. Choosing it is a trust decision by the
host operator; the engine does not contain it beyond the sandbox.

### 6.4 Lightweight/full split and the ACP SDK

- Keep the cargo features. harness-claude: no extra dependency. harness-acp: the official agent-client-protocol SDK
  5.10, default-features=false (we spawn the child; its process/stdio transports are unused). No bespoke JSON-RPC.
- The registry type, ProviderSpec and the manifest parser must not require harness-acp or wheel-kernel: kernel receives
  a plain CredentialFacts struct from callers (kernel sits below std-extensions).
- A build without harness-acp must refuse an ACP provider entry with a named reason, not ignore it. Advertise from the
  registry (GET /v1/engine) so API/web never offer what the build lacks.
- No runtime npm/npx. Built-ins stay pinned in docker/Dockerfile.host; third-party adapters are installed by the
  operator at exact versions.
- RECOMMEND CI clippy + tests for both feature sets; the override of stream-json claude by ACP claude should become
  explicit (provider + transport chosen by the build) rather than HashMap insert order.

sdk-harness's recommendations: (1) `ProviderId` newtype; tolerate unregistered ids on load, refuse on write and start.
(2) A file entry may not override a built-in id. (3) No dynamic extensions (see §6.0). (4) Custom providers: vault-only
auth, no `fallback_vault`, in v1. (5) Store the provider id beside `session_id` and compare before every stdin write
(sdk-runtime, sdk-core). (6) Order: snapshot tests; registry and id type with the built-ins; capability enforcement;
operator file; options to API and web.

### 6.5 Rulings (sdk)

| Point | Ruling |
|---|---|
| Id pattern, for providers, extensions and per-provider agents | `^[a-z][a-z0-9-]{0,62}$` |
| Claude subscription keys | sdk-harness's rule, `read` mode included (§8.3, with C4's key and shape tests) |
| Auth probe | Out of v1; `probe` is a forward key (§4.3) |
| Per-node uid | Does not exist today; the boundary is the project until task 26 V3 |
| Agent adapters per provider | `agents`, `default_agent`, `config_dir_env`, `runtime` (§4.3) |
| Enable record | Host authoritative, enablement in the API, no kernel table (§4.6 c) |

## 7. Host fetch and enable (API and CLI)

**Status: editor's draft; api's and sdk-runtime's sections pending.**

### 7.1 Who can do what

| Action | Who | Notes |
|---|---|---|
| fetch, remove | **Deployment operator only** | API: `WHEEL_OPERATOR_USER_ID` match (task 28 §2.4), 404 otherwise. Host: bearer. |
| list installed, show manifest | Operator; project admin sees the installed list | |
| enable, disable | Project **admin** tier, only among host-installed | 404 below admin |
| anything | Agents, scripts, node tokens | **No route, CLI verb or MCP tool.** Board apply, import and templates cannot enable or install. |

### 7.2 Storage and contract (draft for sdk-runtime and api)

- Host store: `<store>/<id>/<manifest_sha256>/`, root-owned, mounted read-only in docker mode. Two versions can coexist.
- **Store location (adversary C8).** Project uids must read the store, so it must not loosen the host data dir: it lives
  outside the directory holding `host.db` and host secrets. Where a platform gives one volume (Railway `/data`), it is a
  subdirectory, and a test proves traversal grants nothing else: `host.db` is 0600 and no secret file is readable.
- `POST /host/v1/extensions {url | upload, sha256}`, `GET /host/v1/extensions`, `DELETE /host/v1/extensions/{id}/{manifest_sha256}`
  (409 while any project enables it).
- `PUT /host/v1/projects/{id}` carries the project's enabled list; the host refuses entries it does not hold and sets
  `WHEEL_EXTENSIONS` in the spawn contract. The API stores the list in Postgres with an audit row
  (`actor, project, id, manifest_sha256, action, ts`). The host is authoritative over what may run; any engine copy
  is only a cache (§4.6 c). The host passes each entry's digest-list hash itself; the API never supplies it (C1).
- Public API: `GET|POST|DELETE /v1/admin/extensions`, `GET /v1/projects/:id/extensions`,
  `PUT|DELETE /v1/projects/:id/extensions/:extension {manifest_sha256}`. The response says running and saved state, as flags do.
- Enable and disable save at once, then the host restarts that project's engine once, after drain. The response lists
  the agents affected and whether the restart has happened.
- **Upgrade (sdk ruling):** enabling a new hash of an already enabled id replaces it atomically, in one restart. No
  disable first.
- **M2 enable path (sdk ruling).** Hosted: the host passes `WHEEL_EXTENSIONS`
  (`id@manifest_sha256@digest_list_sha256`) to the engine. wheeld: the root-owned `/etc/wheel` config lists the enabled
  `id@sha256` per project; removal is `sudo wheeld extension remove <id>@<sha256>`.
- Disabling a provider that agents use is allowed, and the response lists those agents. They stop being startable
  after the restart.
- **Emergency revocation (adversary C7).** `POST /v1/admin/extensions/:extension/revoke {manifest_sha256}`, operator
  only. The host refuses that hash from the next spawn on, force-disables it in every project (audited), and restarts
  the affected engines. Running children of that provider are **stopped, not drained**. This does not wait for `rm`,
  which stays refused while enabled, or for the flag, which is coarse.

### 7.3 CLI

```
wheel extension ls [--project <id>]
wheel extension show <id>[@<sha256>]          manifest and file list, for review before enabling
wheel extension fetch <manifest url> --sha256 <hex>
wheel extension enable  <id>@<sha256> --project <id>
wheel extension disable <id> --project <id>
wheel extension rm <id>@<sha256>
wheel extension revoke <id>@<sha256>           emergency: disable everywhere and stop it now
```

- **Consent text (adversary C5).** `extension show` and the enable dialog say, in these words, that enabling
  "trusts this provider with every credential and file of the project", until task 26 V3 (not only the declared credential names).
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
- Unpack (adversary C2): decompression and unpacking run in an **unprivileged, secret-free child** (its own uid, no
  host env) writing to a temp dir. The root host process only checks the result and renames it. The operator's hash
  proves identity, not that the archive is harmless. Refuse symlinks, hardlinks, devices, absolute and `..` paths,
  setuid/setgid bits and duplicate entries; count apparent and sparse size against the size and file-count caps.
  Normalise modes: root-owned, 0755/0644, nothing world-writable.
- **Digest list (adversary C1).** The manifest pins archives, not unpacked files, so only the host's per-file digest
  list connects a file to the operator's pin. The host records the list and its SHA-256 at unpack; `WHEEL_EXTENSIONS`
  carries `id@manifest_sha256@digest_list_sha256`; the engine verifies the list against that hash, then every file
  against the list, at every load.
- **Load precondition (adversary C1).** The store, every file and every ancestor directory are root-owned and not
  writable by the engine uid or any project uid. In docker mode the engine is container root, so this is a read-only
  mount, and the engine **checks it** at load: `statvfs` of the store reports `ST_RDONLY`, and neither its effective nor
  its bounding capability set holds `CAP_SYS_ADMIN` (with it, root could remount the store or mount over it). Otherwise the engine refuses the extension with a named reason. That is what makes "verify at load,
  exec at spawn" safe.
- **The loader picks the mode (C1, Q15), per extension, at load,** from the owner and mode of the store, of **every
  file** and of every ancestor, and from whether the engine uid or a project uid can write any of them. The store, every
  file in it and every ancestor are judged, and the **weakest one decides**: one user-writable file inside a root-owned
  store refuses the extension (neither full nor detect-only). Ownership alone never chooses detect-only:

  | What it finds | Operator opt-in | Result |
  |---|---|---|
  | All of it root-owned and not writable (the precondition above) | either | **Full protection** |
  | A user-owned store (the user wheeld runs as, single-uid host) | set | **Detect-only**, with a warning naming the reason |
  | A user-owned store | not set | Refused, with a named reason: otherwise whoever can replace the store would silently downgrade protection |
  | A **mixed** tree: a root-owned store with any user-writable file or ancestor | either | Refused; never treated as detect-only |
  | Anything else: another owner, group- or other-writable, or a user-owned store where uids are separated | either | Refused, with a named reason |

  Tests: root-owned gives full; user-owned with opt-in gives detect with the warning; user-owned without it is refused;
  a mixed tree is refused, opt-in set or not, including a root-owned store holding a single
  user-writable file.
- **Recommended for wheeld: a root-owned store, installed with sudo like a system package.** It meets the precondition,
  so a single-uid wheeld gets full protection for extension files. wheeld, running as the user, cannot write that store,
  so fetch and `rm` are `sudo wheeld extension install <manifest url> --sha256 <hex>` and `… remove`; the API and CLI
  fetch routes answer with a named error that says so. Enable, disable and revoke work as usual. The install command
  unpacks in the unprivileged child (C2), and must be run from a root-owned `wheeld` binary: sudo on a binary that an
  agent can write would run the agent's code as root. A wheeld that itself runs as root needs the read-only mount, as
  docker does.
- **`wheeld extension install` and `remove` run as root on a host where an agent has the operator's uid (adversary
  A1).** A root-owned binary is necessary but not sufficient. These subcommands:
  - read no config file or plugin from a user-writable location: nothing under `~/.config/wheeld`, `$HOME` (sudo may
    keep it) or a path relative to the working directory;
  - read only one configuration file, the root-owned one under `/etc/wheel` described below;
  - take no behaviour from the inherited environment beyond a fixed allowlist. Proxy variables are ignored; the command
    resolves and fetches by the SSRF rules itself;
  - write only under the root-owned store;
  - drop to the unprivileged unpack child (C2) before touching the archive.

  Test: a user-owned config file or environment variable that would redirect the store path or the URL has no effect.
- **Residual on single-uid, even with a root-owned store.** The daemon's own state, which records which installed
  `id@hash` pairs are enabled, stays user-writable. So an agent can switch between or disable **installed** root-owned
  hashes, but cannot introduce code into that store. Concretely, **on a single-uid wheeld an agent can change which
  installed, root-owned extension versions a project enables, or disable them, through the daemon's own state; it cannot
  introduce code.** Full protection buys that and no more. It is not isolation between agents and wheeld: an agent can reach
  whatever the daemon's user can.
- **On wheeld the store path and the opt-in are a CHECKED precondition (sdk ruling).** The extension store path and
  `WHEEL_EXTENSIONS_UNSEPARATED` are read **only** from a root-owned config file (for example
  `/etc/wheel/wheeld.toml`): the file and every ancestor root-owned and not writable by the daemon uid. Never from the
  daemon's environment, a command-line argument or user config.
  - If either is present in the environment, or the file is not root-owned as above, the loader ignores them, logs a
    named reason and runs with **no installed extensions**. It never falls back to detect-only.
  - With no such file there is no store path, so there are no installed extensions.
  - The root install command (A1) takes the store path from the same file.

  So in full mode "an agent cannot introduce code" holds without depending on how the daemon was started. In
  detect-only mode the L4 wording already concedes it. Tests: an opt-in supplied through the environment is ignored; a
  user-owned config file is ignored; a root-owned config file with the opt-in gives detect-only.
- **Detect-only, the explicit fallback for a user-owned store.** The host operator sets
  `WHEEL_EXTENSIONS_UNSEPARATED` to `detect` in the root-owned config file above. It is not settable by environment, UI,
  API, project or flag (no flag weakens a security control). The engine verifies the entrypoint and **every file on every spawn**. The startup
  log, `/v1/engine`, `extension ls` and the consent text all say: **"tampering is not prevented and may not be
  detected"** (adversary L4): an agent on this host has the daemon's uid, so it can rewrite the files and also whatever
  the daemon uses to remember the expected hashes. The check catches accidental or naive tampering, not a deliberate
  attacker. Test: a modified file alone stops the next spawn; the warning carries these words.
- **Default limits (sdk ruling), operator-configurable in the root config:** archive 64 MiB, unpacked 256 MiB,
  10,000 files; WASM memory 256 MiB, with CPU bounded by an epoch deadline equal to the script's `timeout_secs`
  (default 60, max 300); 8 concurrent script runs per project. Refusal codes: `script_depth_exceeded`,
  `script_concurrency_exceeded`.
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
- **The sandbox boundary today is the project.** There is no per-node uid: until task 26 V3, a child can read what the project uid
  can read, including sibling nodes' credential dirs. An installed provider is as exposed, and as dangerous, as a
  prompt-injected agent. On wheeld without uid separation it can reach the operator's files. It can modify installed
  extensions only if their store is user-owned (detect-only mode, §8.1), where tampering is not prevented and may not
  be detected.
- It receives the credentials and conversation of every agent that uses it, and can read sibling agents' credential
  dirs. Enabling **"trusts this provider with every credential and file of the project"** until task 26 V3, and the UI says exactly that (C5).
- The engine believes its ACP events, so it can **misreport cost and turn completion**. `budget.max_usd` cannot be
  enforced on it. `max_turns` can: the ACP session counts turns itself (`acp/session.rs`). The stream-json driver takes
  the CLI's `num_turns`, but no installed provider uses it. Events still pass the F008 session-id check.
- Its output is untrusted text: transcripts, logs and envelopes are escaped and redacted as for any harness.

**Codec modules and connector components** (§3.3) add to the review: a WASM module is instantiated with an empty
import set and refused otherwise; wasmtime itself becomes trusted code parsing untrusted input; limits are tested
with looping, allocating and oversized modules. A connector's frames are untrusted input to the engine (bounded
length, no sender or wire fields), and its network reach is a child's, outside SSRF policy.

### 8.3 Credential keys and vault rules
- The rules are §4.5, plus sdk-harness rule 7 (§6.3 item 7). No installed provider may declare
  `CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN`, and the engine **never exports or serves** a Claude subscription
  credential to an agent whose provider is not built-in, over `read` wires too: not by env, `secret get`, fallback or a
  tool fill on its call. **This deliberately narrows task 31's `read` mode** for those agents. sdk-core owns the kernel
  work, in M2; installed providers cannot ship without it. A provider's names join the credential set, so auth detection
  and redaction apply. It has no `fallback_vault`.
- **What counts as one (adversary C4):** the **vault key** is `CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN`,
  whatever name `inject` gives it; **or** the value has the OAuth shape (`classify_token` says OAuth, an Anthropic
  `sk-ant-oat` value) under **any** key name. Both checks apply to env, `secret get`, fallback and tool fills. For the
  script-output masking of task 31, such a caller counts as unable to read these values.
- Two providers may declare the same name, including `ANTHROPIC_API_KEY`. Declaring grants nothing: values still arrive
  only over the node's own wires. Claude subscription credentials never reach an installed provider (rule 7 above).
  Wiring a vault holding `ANTHROPIC_API_KEY` to one is the user's explicit choice and hands that code the key, so it is
  shown at enable and in the inspector.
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
hash; no Claude subscription credential reaches a non-built-in agent by env, `secret get`, fallback or tool fill, over a
`read` wire too, including renamed by `inject` (`CLAUDE_CODE_OAUTH_TOKEN` as `ACME_API_KEY`) and an OAuth token stored
as `MY_TOKEN` (C4); an extension's `engine_env` does not remove a built-in agent's vault key (C3); a manifest with `probe` is refused; the extension child's env equals the built-in child's env shape (no engine variables); no install script runs; in docker mode a writable store mount, or an engine holding `CAP_SYS_ADMIN`, refuses the
extension with a named reason (C1).
Languages: task 30's R1 to R7 tests run against an installed language of each shape; a WASM module cannot open a file
outside its run dir, reach the network or read the token; `wheel.call` is refused where the node has no wire.

### 8.6 What adversary's verdict depends on
Either of these would turn "no objection" into an objection:
- any path where board or tenant data, an agent or a node token can name a URL, fetch, or enable;
- any loader path that execs from a location writable by a project uid without a per-spawn verify.

### 8.7 Conditions

| Id | Condition | Milestone | Section |
|---|---|---|---|
| C1 | Digest-list hash in `WHEEL_EXTENSIONS`; root-owned, unwritable store or refuse (docker: `ST_RDONLY` and no `CAP_SYS_ADMIN`, checked); loader picks full, detect-only (opt-in) or refuse (Q15) | M2, M3 | §5, §7.2, §8.1 |
| C2 | Unpack in an unprivileged, secret-free child | M3 | §8.1 |
| C3 | `engine_env` and `config_dir_env` reserved for that provider's agents only | M2 | §4.3, §4.5 |
| C4 | Claude subscription credentials withheld by vault key and by token shape | M2 | §8.3, §8.5 |
| C5 | Consent text: "trusts this provider with every credential and file of the project" | M3 | §7.3, §8.2 |
| C6 | Rollback floor enforced, shared with task 31 D1 | M0 release | §9 |
| C7 | Revoke by hash: refuse, disable everywhere, stop children | M3 | §7.2, §7.3 |
| C8 | Store location does not loosen the host data dir | M3 | §7.2 |
| W1 | wheeld reads store path and detect opt-in only from a root-owned config file; otherwise no installed extensions | M2 | §8.1 |
| A1 | Root `wheeld extension install`: no user-writable config, env allowlist, writes only the store, unpacks unprivileged | M2 | §8.1 |
| C9 | Auth and limits on the raw request before any codec; codec never sees `Authorization` | M4 | §3.3 |
| C10 | Extension dialer gets resolved fills: stated, admin-chosen per tool node, built-in by default | M5 | §3.3 |
| L1 | Script callback token: per run, revoked at end, file only | M1a | §3.4 |
| L2 | Script call depth and concurrent-run caps | M1a | §3.4 |
| L3 | Compile cache only root-owned, keyed by module sha256 | M2 | §3.4 |
| L4 | Detect-only wording: "not prevented and may not be detected" | M2 | §8.1 |

## 9. Rollback and flags (task 28)

- One flag, `installed_extensions`: `apply: Restart`, `stage: off`, covering §7 routes and CLI and the
  `WHEEL_EXTENSIONS` load. Off: routes absent, the variable ignored, registry equal to the built-ins, child argv and
  env identical to before. `WHEEL_FLAGS=-installed_extensions` is the kill switch.
- M0 is a refactor and is not flagged.
- Integrity checks, reserved names and authorization are security controls and are **not** flaggable.
- Disable is the per-project rollback; it deletes nothing.
- **Binary rollback (adversary C6):** an engine with the closed enum cannot parse an unknown `harness` value and hides
  that node (§4.1). M0 (tolerant loading) ships in a release **before** anything can create such a value, and rollback
  below that release is **refused while any agent has a non-built-in harness**, with an explicit override. This is the
  rollback-floor mechanism of task 31 D1: one implementation, two callers. A documented floor alone is not enough.
- `rm` of an installed hash is refused while enabled, so a rollback target stays on disk.

## 10. Milestones

M0 to M2 follow sdk-harness's delivery order (§6.4).

| | Content | Owners |
|---|---|---|
| M0 | Needs task 30 M0 merged. Snapshot tests taken first; then the provider registry and `ProviderId` (unknown ids load and refuse to run) with Claude and Codex as built-ins; `DriverRegistry` keyed by it, the ACP override explicit. Auth still matched by built-in id (§4.6 e). No argv, env or stored-value change. **Release boundary: the rollback floor, enforced as in task 31 D1 (C6).** | sdk-core, sdk-harness, sdk-runtime |
| M1a | **Programs first:** task 30 M1 to M3 as task 30 defines them (language hook, engine-owned spawn, string config, web list, validate route), plus the script callback token with L1 and L2 (§3.4). Running a script still needs task 26's gate. | sdk-core, sdk-runtime, sdk-extensions, web, api |
| M1b | Providers: capability enforcement (§6.2); session ownership by provider id; registry-derived name sets; schema string; `providers` in engine info; web reads the list. | sdk-core, sdk-harness, sdk-runtime, web, api |
| M2 | The operator's declaration (file, then manifest), verifying loader, generic ACP provider, `WHEEL_EXTENSIONS`, behind the flag. **`languages` first** (both shapes, `wheel-wasm-run`, the two examples, `docs/EXTENSIONS.md`), then providers. Includes the digest list, load precondition and the three load modes and `wheeld extension install` (C1, Q15), per-provider reserved names (C3). Kernel withholding of Claude subscription credentials, by key and by shape (§8.3, C4, sdk-core). Tested with `qa/harness/fake-acp`. Options to API and web. `EXT-SWAP-1`. | sdk-core, sdk-extensions, sdk-harness, sdk-runtime |
| M3 | Host store and fetch, API routes, CLI, web; unprivileged unpack (C2), consent text (C5), revocation (C7), store location (C8); restart on enable and disable, `EXT-SWAP-2`. | sdk-runtime, api, sdk-extensions, web |
| M4 | Engine call sites resolve codecs by name; WASM codec host with the §3.3 limits and ordering (C9). | sdk-core, sdk-runtime, sdk-extensions |
| M5 | WASM-socket spike; call sites for dialers and listeners; component supervisor and frame protocol; per-node dialer choice (C10). | sdk-runtime, sdk-extensions, sdk-core |

Every milestone: adversary and QA review, coverage at least 90 % per touched crate.

## 11. Open questions, with recommendations

| | Question | Recommendation |
|---|---|---|
| Q1 | May extensions be loaded while the engine runs? | **Answered (Morgan, ruled by PM): no; load at engine start, and swap by restart.** "The task doesn't need to be loaded at runtime so long as whatever process manages the project is able to restart it as well, otherwise it'll need to load at runtime. Whichever is easier, though I'd imagine it's the former. The whole point of this abstraction rabbit hole has been one thing: make anything hot-swappable" |
| Q2 | Script languages from manifests? | **Answered by Q13:** yes, in M2, ahead of codecs, dialers and listeners. |
| Q3 | wheel-core holds provider data only (§4.2). Where do drivers live, and how does a compiled extension supply one? | A driver table in the harness crates, built once from the same frozen registry. (sdk-harness, sdk-runtime) |
| Q4 | Providers that need a custom base URL? | Built into the extension's own files or args, visible in `show`. No routing variables from vaults or manifests (§4.6 d). |
| Q5 | Auth probe? | Out of v1 (ruled): an installed provider is authenticated only when an accepted credential key is wired; an ACP auth error maps to `needs_auth`. |
| Q6 | A listed extension fails verification: stop the engine or skip it? | Skip and report. |
| Q7 | Per-node choice of a provider's agent? | **Answered (Morgan): no in v1;** the provider's `default_agent` runs. |
| Q8 | Signatures? | Not in v1; hash pinning by the operator. |
| Q9 | Resume after the provider's version changes? | Try, and surface a failure. |
| Q10 | Wait for task 26 V3 before shipping installed providers on a shared host? | Do not block: only the deployment operator can install, and the flag is off. State the limit, with C5's text (adversary's agreement depends on it). Morgan may prefer to wait. |
| Q11 | May an extension node read a vault (`inject` only)? | **Answered (Morgan): yes,** with its own adversary review; PM writes the contract row when it is proposed. |
| Q12 | Accept wasmtime as an engine dependency? | **Answered (Morgan): yes,** behind a Cargo feature, pinned (with a CVE watch). |
| Q13 | Which seam gets call sites first? | **Answered (Morgan): programs** (§3.4). "I'd like to (personally) build an extension that implements the wheel interpreter, which can either run within the extension code or be built as a CLI tool like python3 and node." |
| Q14 | May a WASM language pass task 26's script gate without Landlock? | **Answered: conditionally yes** (adversary; accepted by sdk as task 26 plan owner). All five conditions in §3.4. |
| Q15 | Single-uid wheeld: detect-only opt-in? | **Answered (Morgan): yes.** "That's fine". PM adds the root-owned store as the recommended setup; detect-only is the fallback (§8.1). |

The narrowing of task 31's `read` mode for Claude subscription credentials (§8.3, keyed per C4) is **approved by Morgan**.
