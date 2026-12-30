# Task 32: extension-loaded model providers

Primary editor: sdk-extensions. Status: **revised to Morgan's trust ruling below; adversary to re-review properties (a)
and (b) of §8. No code.**

**Ruling (Morgan, via PM), which governs this plan:** "This isn't production code, it's my personal sandbox. Give
extensions full purview. Extensions are treated as trusted code. Agents are the only thing untrusted in any given
project. Isolating the agents from being able to directly read secrets or edit extension binary is the only things I
care about right now."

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
- **Native** third-party code in the engine: no `dlopen`. (WASM codecs are in scope, §3.3.)
- A seam for replacing envelope framing and escaping, wire enforcement, auth or redaction. Those are what hold the
  untrusted agents. Extensions contain no restrictions of their own: they are trusted code.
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
| Trust | Engine code | **Trusted** (Morgan). The agents it serves stay untrusted |
| May register | Agents, programs, codecs, listeners, dialers, providers | Languages and providers (M2), codecs (M4), dialers and listeners (M5) |
| Runs | In process, natively | Child process, or (codecs only) WASM inside the engine |

**Task 30 M0's "no runtime loading" stands** (PM ruling on Q1): extensions are loaded at engine start and at no other
time. What this plan adds is that the set read at start can include host-fetched, out-of-process extensions, so changing
it takes a restart of the engine rather than a new build. Task 30's statement that all extension code carries engine
trust applies to installed extensions too; they differ in how they arrive: data the engine reads, files a child
process executes, and WASM codec modules.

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
| Codec | **(b) WASM** | `PacketCodec` is a synchronous pure transform, so a module needs no imports. IPC per packet and a process per codec would buy nothing. |
| Dialer | **(a) component** | It needs sockets, TLS and usually a vendor library. In a child these exist already. |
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

**Codec rules (M4).** Exports `encode` and `decode` over bytes. Each call has a time limit, a memory cap and an output
size cap (the §3c message and value limits), so a broken module cannot hang the engine. A failure fails that packet
visibly; it never falls back to another codec or passes bytes through. `decode` cannot set `from`: the engine assigns
it, as the trait already requires, and output goes through the normal envelope escaping. wasmtime sits behind a Cargo
feature at a pinned version.

**Dialer and listener rules (M5).**
- A component is a child started through `child_command`, speaking length-prefixed frames
  (`dial`, `accept`, `data`, `close`, `error`) on a descriptor it inherits. No port and no engine token.
- The engine adapts that channel to `SocketDialer` / `SocketListener`. One process per (project, component),
  started on first use, restarted with backoff, stopped with the engine. A listener cannot idle-park, so each one is
  a standing cost; cap them per project.
- A listener attaches to an **extension node**, which already exists and may only `send` to agents. So the board
  shows and limits where its input can go. The engine sets the sender; a frame cannot claim to be a user or agent.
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
- **The script gate.** On main no Script node runs where the child shares the engine's uid, even with
  `WHEEL_SCRIPT_EXEC=1`. **Ruled (Q16; PM):** there is no task 26 sandbox gate. A script run needs the operator's
  `WHEEL_SCRIPT_EXEC=trusted`, and only agents with `may_write_scripts` (per agent, default false, set by the operator
  only) may create or edit script source. sdk-runtime ships both in one change; this plan does not. An extension language
  of either shape runs exactly when python does.
- **Precondition for `WHEEL_SCRIPT_EXEC=trusted` (finding 070; sdk-runtime's change).** The engine refuses to start in
  that mode, with a named reason, unless `wheel.db` (with `-wal` and `-shm`), the scripts directory and every ancestor
  of the run directory are unwritable by agent uids, and python runs with `-I` and a fixed `HOME`. Otherwise any agent
  can change script source or wires with no API call, and `may_write_scripts` restricts nothing. sdk-runtime delivers this
  through the engine uid split (`sdk/engine-uid-split-plan`, 54f1999e, not yet cleared by adversary). **Trusted mode
  refuses until that split, including per-node uids, lands** (PM ruled both into one batch). With one shared agent uid,
  an agent without `may_write_scripts` could read the token file of one that has it and edit scripts through the API.
- **Script runs are trusted (Q16, Morgan).** This plan puts no containment on a run. **A script can read the project's
  secrets, and so can any agent allowed to write scripts.**
- **A script cannot call `wheel` back today.** The runner passes no token and no engine URL, and stdin is closed,
  although the contract says a script runs with a token scoped to its own wires. An orchestration language needs this
  (our reading of "wheel interpreter"; Morgan to correct). M1a implements it for **every** language: a per-run token
  file for the script node, and the engine URL. It is not in task 30's plan, so it is added here and reviewed there.

**Rules for the callback (M1a; a new capability, with its own adversary review there).**
- **The token (adversary L1)** is per run and scoped to the script node's wires. It is revoked when the run ends, on
  timeout and when the process group is killed, and is not reusable by another run. It is never on argv or in env. A CLI
  interpreter gets it as a 0600 file. **The WASM runner gets it over an inherited descriptor, not `WHEEL_TOKEN_FILE`**,
  under §8.2's S1 rule: the runner is installed root-owned and exec-only, so it is non-dumpable from `execve`.
- **Recursion and fan-out (adversary L2).** With a callback a script can `wheel run` itself, or A → B → A, and an
  endpoint → script wire makes that reachable from public ingress. The run token carries a call depth (default limit 4), and a
  project has a cap on concurrent script runs (default 4). They refuse with `script_depth_exceeded` and
  `script_concurrency_exceeded`. Test both. These are robustness limits against runaway runs, not containment.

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
pinned, Cargo feature), which the engine starts as a **child** like any interpreter. It runs agent-written source, and the
engine holds the vault key, so it is never run inside the engine: a crash stays in the child and wasmtime stays out of the
process holding the key. No sandbox claim is made for it. That is engine code once, not per
extension. So wasmtime arrives in M2, not M4.

| | WASM in a runner child (chosen) | WASM inside the engine | Out-of-process component on a socket |
|---|---|---|---|
| Where a failure lands | In the child | In the engine process, which holds the vault key | In the child |
| Startup | Process start plus module compile per run; measure in M2 | Cheapest | Long-lived, so no per-run cost |
| Fit with one-run-per-call | Same path as (a) | A second execution path | Adds a protocol and state between runs; nothing (a) lacks |

How a run maps, the same for both shapes:

| | (a) CLI | (b) WASM |
|---|---|---|
| stdin | closed, as today | closed |
| args | argv after the fixed lists | WASI argv; `argv[0]` is the language id, then the same lists, file and args |
| env | cleared allowlist; `HOME` a per-run unwritable dir (R3b); no manifest env | what the runner passes; not part of the v1 contract |
| files | the per-run script dir | that dir at guest path `/work`, the script passed as `/work/<main_file>` |
| network | the child's | use `wheel.call` |
| exit code | returned as is | `proc_exit` code; a trap is a failed run with one line on stderr |
| output | stdout and stderr, 1,000,000-byte cap each | the same |
| timeout | `timeout_secs` (default 60, max 300), process group killed | the same, plus a memory limit in the runner |
| calling `wheel` back | the `wheel` CLI or HTTP, with the script node's token | a host import, `wheel.call`, served by the runner with that token; the module never sees the token |

`wheel.call` exposes only the `/v1/cli/*` surface, so wire checks are the node's.

**`wheel.call`, v1 ABI (sdk ruling; sdk-runtime implements it in M2).**
`(import "wheel" "call" (req_ptr, req_len, resp_ptr_out, resp_len_out) -> i32)`, and the module **exports**
`wheel_alloc(len) -> ptr`.
- **Response (W2).** The runner holds the whole response (cap 1 MiB, the CLI's read ceiling), calls `wheel_alloc`,
  writes it there and returns the HTTP status. It writes that address to `*resp_ptr_out` and the length to
  `*resp_len_out`; both are zero when there is no response. There is no truncation. A negative result is `-1` refused before sending, `-3` runner error,
  or `-4` response over the cap. **After `-4` the call is not re-sent**; it may have taken effect.
- **Re-entry (W2a).** `wheel_alloc` is guest code running during a host call: a `wheel.call` made from inside it is
  refused with `-1`, and the run's epoch deadline still applies there.
- **Request shape (W3).** Only `{method, path, body}`: no headers, scheme or host. The runner adds the run token itself
  and builds the URL from the engine base plus that exact path. Methods come from an allowlist, the ones the CLI uses
  (`GET`, `POST`).
- **Path (W3, P1): an allowlist, checked before anything else.** The part before the first `?` holds only
  `[A-Za-z0-9/_-]`, has no empty segment, and starts with `/v1/cli/`. CLI paths are fixed literals and values go in the
  query, so this one rule refuses every encoding (`%2e`, `%2f`, `%5c`, `%252e`, `%3F`, `%23`), dots, backslashes,
  control characters, spaces and non-ASCII. The query never takes part in routing and may hold percent-encoded values.
- **No fragment, no smuggling (P2).** `#` is refused anywhere, query included: a URL parser would silently drop what
  follows, and the query run would not be the one checked. The query is visible ASCII only (0x21 to 0x7E): no control
  characters, spaces or non-ASCII, since the request may go raw over the unix socket.
- **The runner builds the request (P3).** URL = fixed base + validated path + `?` + query, by concatenation: never
  `Url::join` or anything else that re-resolves the guest path. The only headers are `Authorization` (the run token)
  and `Content-Type`, never guest-supplied.
- **Memory and size (W4).** Every pointer and length, the one `wheel_alloc` returns included, is bounds-checked against
  guest memory; a violation traps the guest, and host memory is never read. A request over 1 MiB is `-1`,
  refused before sending, and `req_len` is checked against it **before any copy or
  allocation from guest memory**. Test: a `req_len` over 1 MiB with an out-of-bounds `req_ptr` returns `-1`, not a trap,
  so nothing was read.
  The engine still applies each route's own limit (message 256 KiB, ctx or table row 1 MiB), so a chest blob over 1
  MiB cannot go through `wheel.call` in v1, in either direction; the `wheel` CLI and chest routes carry it.
- **Host memory (W4; sdk ruling).** Defaults: 4 concurrent runs per project, depth 4, 256 MiB per run. Worst case per
  project is about 1 GiB of module memory (4 × 256 MiB) plus about 32 MiB of buffers (4 × 4 × (1 MiB request + 1 MiB
  response)), counted against the runner and engine budget. Both the concurrency cap and the per-run memory cap are
  operator-configurable in host config (the root config on wheeld), never per request. If a deployment cannot spare
  this, the concurrency cap is what gives first. Test: at the cap, the runner's counted buffer
  bytes stay within the bound, and one more run is refused with `script_concurrency_exceeded`.
- Tests: `/v1/cli/../agents/x/start`, `/v1/cli/%2e%2e/x` and `/v1//cli/` each give `-1`; a bad pointer traps; an
  oversize request gives `-1`; an oversize response gives `-4` and the call happened once; `/v1/cli/read?addr=notes%2Frow`
  passes and `/v1/cli/%2e%2e/x?y` is refused. Also `-1`: `/v1/cli/%2E%2E/x`, `/v1/cli/x%3F`, `/v1/cli/x%252e`, CR or LF
  in the path, query or method, a space in the path or query, `#` in the query, and a `wheel.call` from inside
  `wheel_alloc`.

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
  sha at fetch, and installed files are verified at load (§8.1). A manifest never holds a value.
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
  CLAUDE_CONFIG_DIR and CODEX_HOME, which mean the same thing. It is reserved for that provider's agents.
- `engine_env` is the OTHER names the provider's code sets or relies on: reserved for that provider's agents only, and
  given no value by the engine.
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
- **Reserved extension id (sdk-core, M2).** `resolve` matches the id grammar but is refused as an extension id by the
  manifest validator: §7.4 uses it as a route segment. Test: a manifest with `"id": "resolve"` is refused by name.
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
- At manifest load, refuse: a credential name that fails valid_env_name or is reserved; an engine_env name equal to any
  provider's credential name (otherwise one extension could reserve ANTHROPIC_API_KEY and break claude). The Claude
  session conversion stays built-in and claude-only.
- **C4, task 15 policy (kept; approved by Morgan).** Also refused as a credential name: CLAUDE_OAUTH_SESSION and
  CLAUDE_CODE_OAUTH_TOKEN.
- A provider's engine_env and config_dir_env names are reserved **for that provider's agents only**, never
  project-wide. This is correctness, not containment: one manifest must not stop another agent's vault key from
  working. The set passed to the kernel is per agent (the built-ins' plus its own provider's), and a stored key that
  becomes reserved is skipped at spawn and reported in skipped_env (reason reserved).
- The static `is_credential_key` and `reserved_env_name` become a names set (built-ins plus enabled providers) passed
  explicitly into the kernel functions, not a global. Fallback splitting uses the union; auth detection uses the agent's
  own provider's names.

### 4.6 sdk-core's open questions, with recommendations
a. Unknown id: carry and refuse to run (above).
b. Hot enable without restart: no (ruled, Q1). Enable and disable take effect at an engine restart.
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
- The list is read once, at start. Enable and disable take effect when the host restarts that project's engine
  through the existing restart path. Changes saved together take **one** restart.
- **A running turn.** Recommended: the existing drain, so the turn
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
  no Claude subscription keys (§8.3), refused under `ApiKeyOnly`. Plus hash-pinned artifacts that only the host operator fetches.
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

### 6.3 What a provider declaration does not change

A provider is trusted code; the agent it runs is not. So these hold for every provider. Items 1-4 and 6, and env_clear
in 5, exist today; the reserved env names (5) are a requirement the plan must add. No manifest field turns off:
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
7. Credential rules: values arrive only over the node's own wires, under task 31's read/inject modes. **C4, task 15 policy (kept; approved by Morgan).**
   Claude subscription credentials (CLAUDE_OAUTH_SESSION, CLAUDE_CODE_OAUTH_TOKEN) are never exported to or readable by
   a non-built-in provider; a file provider cannot claim those key names; ApiKeyOnly refuses non-built-ins before any
   token-shape check.
8. Self-reports are taken as reported: cost, usage, limits, model lists. CONSEQUENCE to state in the plan: max_usd cannot be
   enforced for a provider that reports no cost (codex today) or lies. max_turns is engine-counted and is the only hard
   budget. Bound and escape all reported strings, which carry agent output.

Also: a provider program runs with the agent's credentials and full tool access. Choosing it is a trust decision by the
host operator.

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
| Claude subscription keys | Never to installed providers, `read` mode included (§8.3). Kept; approved by Morgan |
| Auth probe | Out of v1; `probe` is a forward key (§4.3) |
| Per-node uid | Does not exist today; the boundary is the project until task 26 V3 |
| Agent adapters per provider | `agents`, `default_agent`, `config_dir_env`, `runtime` (§4.3) |
| Enable record | Host authoritative, enablement in the API, no kernel table (§4.6 c) |

## 7. Host fetch and enable (API and CLI)

**Status: the API part is api's (§7.4, sdk-ruled); sdk-runtime's part is still the editor's draft.**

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
- Host routes, the per-project enabled set, the API routes and the audit trail are in §7.4. The host is authoritative
  over what may run; any engine copy is only a cache (§4.6 c). The host passes each entry's digest-list hash itself;
  the API never supplies it (C1).
- Enable and disable save at once, then the host restarts that project's engine once, after drain. The response lists
  the agents affected and whether the restart has happened.
- **Upgrade (sdk ruling):** enabling a new hash of an already enabled id replaces it atomically, in one restart. No
  disable first.
- **M2 enable path (sdk ruling).** Hosted: the host passes `WHEEL_EXTENSIONS`
  (`id@manifest_sha256@digest_list_sha256`) to the engine.
- **wheeld, at every milestone (sdk ruling).** The root-owned `/etc/wheel` config is authoritative for what a project
  has enabled. It changes only through `sudo wheeld extension enable <id>@<sha256> --project <id>` and `disable <id>
  --project <id>`; `wheel extension enable` and `disable`, and the API routes, answer a wheeld with a named error that
  points to sudo. Removal is `sudo wheeld extension remove <id>@<sha256>`. `enable` and `disable` print that the change takes effect when the project's
  engine restarts, and to restart wheeld. wheeld has no `restart` subcommand, so the operator restarts it however it is
  run. Nothing restarts implicitly (Q1: a swap is one engine restart).
- Disabling a provider that agents use is allowed, and the response lists those agents. They stop being startable
  after the restart.
- There is no revoke in v1. To take an extension out, disable it, or turn the flag off.

### 7.3 CLI

```
wheel extension ls [--project <id>]
wheel extension show <id>[@<sha256>]          manifest and file list
wheel extension fetch <manifest url> --sha256 <hex>
wheel extension enable  <id>@<sha256> --project <id>
wheel extension disable <id> --project <id>
wheel extension rm <id>@<sha256>
```

- `--sha256` is required. The CLI never trusts a hash served next to the download, and prints what was stored.
- These are **operator commands** and must never use the node token. Today `Engine::from_env` always reads
  `WHEEL_TOKEN_FILE`; `extension` takes its own path: `--api-url` (or `WHEEL_API_URL`) and `--token-file` (or
  `WHEEL_API_TOKEN_FILE`), an existing API token (on hosted, `fetch` and `rm` refuse it and use the interactive Session from `wheel login`: E1, §7.4). No token on argv. `wheeld`'s operator-token file works directly.
- If `WHEEL_TOKEN_FILE` is set and no operator token file is given, the command refuses (exit 3) before any request.
- Exit codes follow the CLI: 3 denied, 4 not found, 1 other.

### 7.4 API: routes, storage, fetch, audit, flags (api)

**Principles.** The host is authoritative for what is installed and what may run. The API holds who enabled what, the audit trail, and the push to the host. Nothing else. Nothing that board data, an agent, a script or a node token can reach names a URL, fetches, enables or touches the store (§8.6).

#### (1) Endpoints

Host operator: the F4 `Operator` extractor. `WHEEL_OPERATOR_USER_ID` exact match, or the token-only owner via ApiToken/local Session. Every rejection, auth included, is **404 before the body is read**, and other methods get 404 too, as on the flags routes.

**E1 (adversary; sdk ruling): on hosted, fetch and remove take an interactive Session only.** `POST` and `DELETE
/v1/admin/extensions` install code that runs in every tenant's engine, and operator API tokens end up in board vaults
(wheel-on-wheel, bootstrap), so a token-capable install route would let an agent install host-wide code. They refuse
ApiToken authentication; there is no new scoped token kind in v1. This narrows the extractor above for those two routes
only. Per-project enable and disable via `ProjectAdmin` stay token-capable, since they only choose among installed
hashes. The CLI still works: operator `wheel login` (M3 device flow) yields an interactive Session, and `wheel extension
fetch` and `rm` use it. What is refused is a long-lived ApiToken, which can sit in a vault.
Test: an operator ApiToken gets 404 on `POST` and `DELETE /v1/admin/extensions`.

| Route | Does |
|---|---|
| `GET /v1/admin/extensions` | Installed list, read from the host: `id, version, manifest_sha256, digest_list_sha256, size, source_url, fetched_at, fetched_by`, plus `enabled_in` (the project ids that have it enabled). |
| `GET /v1/admin/extensions/{id}/{manifest_sha256}` | Manifest and file list, from the host. |
| `POST /v1/admin/extensions {"url", "sha256"}` | API forwards to `POST /host/v1/extensions`; the host fetches (3). Idempotent on `(id, manifest_sha256)`: an existing install answers 200 with it, so retrying after a timeout is safe. 201 on a new install. |
| `DELETE /v1/admin/extensions/{id}/{manifest_sha256}` | Host refuses with `409 extension_enabled {projects}` while any project enables it, so a rollback target can't vanish. |
| `GET /v1/admin/extensions/audit?since=` | The audit trail (4). |

Project admin: the F4 `ProjectAdmin` extractor, 404 below admin, the path id cross-checked against `x-project-id`.

| Route | Does |
|---|---|
| `GET /v1/projects/:id/extensions` | Host-installed list, each with `saved` (this project's enabled hash or null), `running` (from the engine's `/v1/engine`), `pending` (saved ≠ host-acknowledged), `restart` (`none` \| `pending` \| `done` \| `failed`), plus recent history. |
| `PUT /v1/projects/:id/extensions/{id} {"manifest_sha256"}` | Enable, or upgrade to another installed hash (one restart, no disable first, sdk ruling). |
| `DELETE /v1/projects/:id/extensions/{id}` | Disable. Deletes nothing. |

- Write responses: `{saved, pushed, restart, affected_agents: [{id, name}]}`. `affected_agents` lists the agents whose provider this changes (disable or upgrade) and is computed from the board read. A disable is allowed; the list is the warning.
- Write errors:
  - 400 `bad_extension` for a malformed hash;
  - 409 `extension_not_installed` for a hash the host doesn't hold, checked against the host list before the write transaction;
  - 409 `diverged` while the layer is diverged (as in flags);
  - on wheeld, 409 `extensions_managed_by_root`, whose message names the `sudo wheeld extension …` command (sdk ruling).
- No route for members below admin, guests, node tokens, MCP tools or the CLI's node-token path.
- Board apply, import, templates, components and instantiate never carry or change an enablement. They have no field for it and none is accepted.
- The engine proxy must not reach `/host/v1/extensions*`. Proxied paths are confined under `/host/v1/projects/{p}/engine/`. A traversal-matrix test like F4's (`flags.rs:1194`) covers the new host paths.

**Host contract (sdk-runtime implements, M3):**
- `POST /host/v1/extensions {url, sha256}`
- `GET /host/v1/extensions`
- `GET /host/v1/extensions/{id}/{sha}`
- `DELETE /host/v1/extensions/{id}/{sha}`
- `PUT /host/v1/projects/{id}/extensions {generation, enabled: [{id, manifest_sha256}]}`: a full replace, 404 if the project record is missing.
- `GET /host/v1/projects/{id}/extensions` → `{generation, enabled, running}`

The per-project PUT is a **dedicated route, not `PUT /host/v1/projects/{id}`**, for the reason F4 gave: an enablement write must never carry `engine_secret` or `vault_key`, and must never re-create a deleted project. The plan draft's "`PUT /host/v1/projects/{id}` carries the project's enabled list" should change to this. The host computes `digest_list_sha256` itself and the API never supplies it (C1).

**Push protocol: reuse F4 §2.4a unchanged.**
- A project's enabled set is one more layer, `extensions:<project>`, on the same never-reset generation counter, bumped in the write transaction.
- The echo rule applies: pushed only on a 200 echo equal to the sent generation. A 409 `stale_generation` means superseded.
- Restore detection marks the layer diverged with no auto-push, resolved by `POST /v1/projects/:id/extensions/resolve {keep}`. Resend applies to a host that lost the layer.
- Adding `"resolve"` to the reserved segments is not needed (extension ids live under `/{id}`), but the route table must keep `resolve` unusable as an extension id. The manifest validator reserves it, and so does sdk-core's id rule.
- Recommended: one protocol with two reviewed callers, not a second one.

**Who restarts (recommended):**
- The host restarts the project's engine itself when it accepts a changed set: drained, as task 28 §2.3a does. The API never calls `/restart` for it, so one change can't cause two restarts.
- Changes landing during a drain coalesce: one restart, with the newest accepted generation.
- A stopped project restarts nothing; the set applies at its next start.
- The host reports restart state in `GET …/extensions`, and the API shows it as `restart`.

#### (2) Storage

- **Host: authoritative for installs and running.**
  - `host.db` table `extensions (id, manifest_sha256, digest_list_sha256, version, size, source_url, fetched_at)`, plus the store `<store>/<id>/<manifest_sha256>/` (§7.2, §8.2 C8: outside the directory holding `host.db`, root-owned, read-only to project uids).
  - Per-project enabled sets with their generation in `host.db`.
- **API (Postgres/SQLite): who wants what, and the trail.**
  - `project_extensions (project_id, extension_id, manifest_sha256, generation, updated_at, updated_by)`, with the layer state (`pushed_generation`, `resend`, `diverged_generation`) in the F4 layer table.
  - The `extension_audit` table (4).
  - **No catalog mirror:** the installed list is always read from the host, so the two can't drift. The API holds no manifests or artifacts.
  - Deleting a project deletes its rows; the host drops its set with the project record.
- **Hand-off to an engine.** At spawn the host sets `WHEEL_EXTENSIONS=id@manifest_sha256@digest_list_sha256,…` (sorted by id) for the enabled entries it holds, and makes the store readable:
  - docker: a read-only bind mount, checked by the engine (§8.1);
  - process backend: the root-owned store path, read-only to the project uid.
  - Entries the host doesn't hold are never passed. The engine verifies every file against the digest list (C1) and skips a failure loudly (Q6).

#### (3) Fetch path

- **Only the host fetches.**
  - The API forwards `{url, sha256}` and reads no extension body itself, so engine-body-caps style ceilings never have to cover 64 MiB archives on a shared API replica.
  - The engine has no fetch code path for extensions.
  - Nothing inside a sandbox can reach a fetch: there's no route a node token passes, the host routes are bearer-gated, and the proxy-confinement test above covers them.
- **Sources:**
  - `https` only.
  - The operator supplies the manifest's SHA-256 (required, 64 hex). A hash served next to the download is never trusted.
  - Each artifact is pinned by the manifest's own `sha256` and `size`. Only the artifact for this host's platform is fetched.
  - No credentials are sent (no auth headers, no vault refs) in v1. A private source isn't supported. Recommended: say so; don't add a vault ref.
- **SSRF:** the same policy as tool calls and `mcp.url` (contract §3d, and the shared `wheel_board` checker the engine uses):
  - resolve once and pin the IP;
  - at most 3 redirects, each re-validated, never https → http;
  - deny loopback, RFC1918, link-local, `*.internal`, `*.railway.internal` and the host's own addresses;
  - normalise IPv6-mapped, octal and decimal forms.
  - No allowlist bypass for the operator. A test fetches from a redirect to `127.0.0.1` and from a name that resolves private, and both are refused with `400 fetch_refused {reason}`.
- **Limits:**
  - manifest ≤ 1 MiB, its hash verified before parsing;
  - each archive capped at the smaller of its declared `size` and 64 MiB, hashed while streaming, aborted the moment it passes the cap;
  - unpacked ≤ 256 MiB and 10,000 files (§8.1 defaults, operator-configurable in host config, not per request);
  - timeouts of 10 s connect and 120 s per artifact.
  - The API holds the request open up to 180 s on this route only (its own timeout, not `PROXY_TIMEOUT_SECS`). Past that, a 504 is safe to retry because the fetch is idempotent.
- **Atomicity:** unpack into a temporary directory in the store's filesystem, verify everything, then rename. Any failure stores nothing (§8.1). Concurrent fetches of the same `(id, sha)` coalesce on the host.
- Fetch failures are named:
  - `fetch_refused` (SSRF or scheme);
  - `hash_mismatch` (manifest or artifact);
  - `too_large`;
  - `bad_archive` (link, device, `..`, setuid or a duplicate entry);
  - `bad_manifest`;
  - `no_artifact_for_platform`.
  - API answers 400/422 with the code; 502 only when the host is unreachable.

#### (4) Audit and events

- **`extension_audit` table:**
  - Columns: `ts, actor, actor_kind (user | api_token | system), scope (host | project), project, extension_id, manifest_sha256, from_sha256, action, outcome, detail`.
  - Actions: `fetch`, `remove`, `enable`, `disable`, `upgrade`, `resolve`, `restore`, `restart`.
  - Outcomes: `saved | pushed | refused:<code> | done | failed`.
  - The actor is resolved like flags: `user:<id>`, `system:restore`, `system:host`.
- **Written in the same transaction as the change**, the F4 Low 1 lesson: setting, generation bump, audit row and pending mark together, all or nothing.
- **What gets a row:**
  - A fetch or remove gets one row after the host answers, success or a named refusal: refusals are audited too, since a refused fetch of an odd URL is exactly what an operator wants to see.
  - Restart outcomes are `system:host` rows, written when the API next reads the host's state for that layer (each write, each GET).
- One request-log line per change. No values are secret, but URLs are logged without query strings, in case an operator pastes a pre-signed URL.
- **Readers:**
  - The operator reads all of it via `GET /v1/admin/extensions/audit`.
  - A project admin sees their project's rows in `GET /v1/projects/:id/extensions`.
  - No pruning in v1.
- **Live event:** none from the API, since the API has no event bus. The engine's `/v1/engine` and `/v1/primitives` after the restart are the running truth, and the web shows `saved` vs `running` as it does for flags.

#### (5) Flags and rollback (task 28)

- **`installed_extensions`** (`apply: Restart`, `stage: off`, host scope) gates three things:
  - the API routes above, which answer 404 while off (the same "never says it exists" rule as the operator routes);
  - the host's `/host/v1/extensions*` routes;
  - the engine's `WHEEL_EXTENSIONS` load.
  - Enabling it host-wide needs `confirm_experimental` (F4).
- **Off keeps the data:** enablements, installs and the audit stay. The host passes an empty `WHEEL_EXTENSIONS` and drain-restarts every project whose set was non-empty, through `POST /host/v1/flags/apply`. Turning it back on restores each saved set, again with one restart per affected project.
- **Kill switch:** `WHEEL_FLAGS=-installed_extensions` on the host. It's env-locked, so the admin API can't turn it back on.
- **Per-project rollback** is a disable, or an "upgrade" back to an older installed hash, one restart either way. That's why `DELETE` of an installed hash is refused while any project enables it.
- **Not flaggable:** integrity checks, the operator and admin gates, SSRF, size limits, reserved ids, C4 withholding.
- **Binary rollback:** C6's floor applies. The API adds nothing beyond refusing writes for provider ids the engine reports as unknown.

#### Open questions (api), with recommendations

**sdk accepted API1 to API8 as written.** On hosted the host drain-restarts and coalesces; on wheeld `enable` and
`disable` print the restart message (§7.2).

| | Question | Recommendation |
|---|---|---|
| API1 | Synchronous fetch or a job with polling? | Synchronous, 180 s, idempotent on `(id, sha)`. It's operator-only and rare; a job table is more surface for no user. |
| API2 | Upload through the API (`upload` in the §7.2 draft)? | Not in v1. A 64 MiB body through shared API replicas undoes the body caps. Operators host the file, or use `sudo wheeld extension install` locally. |
| API3 | Carry the enabled set on `PUT /host/v1/projects/{id}`? | No: a dedicated route under F4's protocol (secrets never re-sent, no re-create on delete, stale/echo/restore already reviewed). |
| API4 | Who triggers the restart? | The host, on accepting a changed set: drained and coalesced. The API never calls `/restart` for it. |
| API5 | Can members below admin see the installed list? | No: the providers an agent can use already show in engine info and the agent inspector. The list itself is admin. |
| API6 | Cap on extensions enabled per project? | 16, with a refusal code `too_many_extensions`. It bounds spawn env size and load time. |
| API7 | Should the API mirror the catalog? | No: the host is authoritative, and a mirror is a second truth that can drift. |
| API8 | Remove the last version an enabled project could roll back to? | Refused only while enabled, as drafted. Keeping older hashes around is the operator's choice. `GET` shows `enabled_in`, so the cost is visible. |

Tests (QA assigns IDs):
- every write route with a node token, guest, prompter, member and non-owner → 404, and nothing reaches the host;
- the proxy-confinement matrix for `/host/v1/extensions*`;
- an enable of a hash the host doesn't hold → 409 and nothing saved;
- a late, out-of-order push of an older set never lands, using F4's tests 1, 2 and 11 reused on the new layer;
- fetch SSRF refusals (redirect to loopback, private resolution);
- a hash mismatch stores nothing;
- the flag off → routes 404 and an empty `WHEEL_EXTENSIONS` at the next spawn;
- an audit row exists for every change and every refusal, and a failed audit insert rolls back the change.

## 8. Security (for adversary)

Extensions are trusted code; agents are untrusted. The plan protects two properties and does not try to contain an
extension:

- **(a)** an agent reads secrets only through its own node's read and inject wires (task 31);
- **(b)** an agent cannot modify an extension's files.

### 8.1 (b): agents cannot modify extension files

- **Load precondition (C1), checked at every load.** The store, every file in it and every ancestor directory are owned
  by root, or by a dedicated uid that neither the daemon, the engine nor any agent runs as, and are not writable by any
  of those. The **weakest item decides**: one user-writable file inside a root-owned store refuses the extension. In
  docker mode the engine is container root, so the store is a read-only mount, and the engine checks it: `statvfs`
  reports `ST_RDONLY`, and neither its effective nor its bounding capability set holds `CAP_SYS_ADMIN`. Anything that
  fails is refused with a named reason.
- **A user-owned store gives no protection; use the root-owned store.** That warning is in the docs and in the refusal's
  reason. There is no mode that loads from one.
- **Integrity.** The operator supplies the manifest's SHA-256; the manifest pins each artifact's SHA-256 and size; any
  mismatch stores nothing. The host records a per-file digest list and its SHA-256 at unpack, `WHEEL_EXTENSIONS`
  carries `id@manifest_sha256@digest_list_sha256`, and the engine verifies every file against it at load.
- **Fetch and unpack.** https only, through the existing SSRF policy, with size and time limits. Refuse symlinks,
  hardlinks, devices, absolute and `..` paths, setuid and setgid bits and duplicate entries (a link in the store could
  point at a file an agent can write); count apparent and sparse size against the caps. Normalise modes: root-owned,
  0755/0644, nothing world-writable.
- **On wheeld the store path comes only from a root-owned config file (W1)**, for example `/etc/wheel/wheeld.toml`, the
  file and every ancestor root-owned and not writable by the daemon uid. Never from the daemon's environment, a
  command-line argument or user config. If a store path is present in the environment, or the file is not root-owned as
  above, the loader ignores it, logs a named reason and runs with no installed extensions. No file means no installed
  extensions.
- **wheeld installs with sudo** into the root-owned store, like a system package: `sudo wheeld extension install
  <manifest url> --sha256 <hex>` and `sudo wheeld extension remove <id>@<sha256>`, and enables and disables with `sudo
  wheeld extension enable|disable`. The API and CLI fetch, enable and disable routes answer
  with a named error that says so. Run them from the root-owned copy (X2).
- **Those commands run as root on a host where an agent has the operator's uid (A1)**, so an agent must not be able
  to steer what they install or enable:
  - read no config file or plugin from a user-writable location (nothing under `~/.config/wheeld`, `$HOME`, which sudo
    may keep, or a path relative to the working directory); the only config is the root-owned one above;
  - take no behaviour from the inherited environment beyond a fixed allowlist; proxy variables are ignored;
  - `install` and `remove` write only under the root-owned store; `enable` and `disable` write only the root config.
- **X2: the root commands run from a root-owned copy the updater never touches (sdk ruling).**
  - The installer, running as root, places wheeld at a root-owned path, for example
    `/usr/local/libexec/wheel/wheeld`, every ancestor root-owned and not group or other writable, separate from the
    self-updated `bin_dir`. `sudo <that path> extension …` is the documented command, and the named errors that point to
    sudo name it. Refreshing the copy means running the installer again as root.
  - **Backstop in code:** with euid 0, every `wheeld extension` subcommand refuses unless `/proc/self/exe` and every
    ancestor pass the C1 test (weakest item decides), and the refusal names the path. Test with a user-writable copy.
  - The store and config formats carry a version, so an admin copy older than the daemon refuses clearly instead of
    misreading.
- **Residual on a single-uid wheeld (X3):** the daemon binary, and the engine inside it, are writable by the agents'
  uid, so an agent can run a build that ignores the root config and loads any installed hash. So it **can choose among
  installed, operator-approved versions, but cannot add or change extension code.**
- **Default limits (sdk ruling), operator-configurable in the root config:** archive 64 MiB, unpacked 256 MiB,
  10,000 files; WASM memory 256 MiB, with an epoch deadline equal to the script's `timeout_secs` (default 60, max 300);
  4 concurrent script runs per project. Refusal codes: `script_depth_exceeded`, `script_concurrency_exceeded`.
- No signatures in v1 (Q8): the operator choosing the hash is the trust decision.

Tests: a root-owned store loads; a user-owned store is refused; a root-owned store holding one user-writable file is
refused; in docker mode a writable mount, or an engine holding `CAP_SYS_ADMIN`, is refused; a store path from the
environment or a user-owned config file is ignored; a root-owned config file loads; a user-owned config or environment variable does not redirect the
root install's store path or URL; a modified file is not loaded.

### 8.2 (a): agents read secrets only through their own wires

The provider is trusted, but the agent running on it is not, so it is started like any agent:

- through `child_command` (`env_clear` plus the allowlist), with the same process group, profile, per-node config and
  credential directory, idle parking and budget handling;
- with the node's own token, so only that node's wires;
- with vault values only over wires from **that node**, under task 31's read and inject modes;
- with no engine secret, vault key, host socket or other project.

**Where each secret-holding extension process keeps its secrets, and what keeps other agents out (S1).** The aim is a
separate uid, or a non-dumpable process plus private 0700 files.

| Process | Its secrets live in | What keeps **other** agents from reading them |
|---|---|---|
| Provider child (M2) | Its env, and its node's 0700 config and credential directory, as for built-in harnesses | **Only the project boundary, until task 26 V3.** Every agent in a project shares a uid, so 0700 does not separate them, and another agent can read both the directory and `/proc/<pid>/environ` |
| Dialer or listener with injected vault keys (M5, Q11), or anything else not acting as the agent | At rest in the engine's encrypted vault; in transit on the descriptor the engine already speaks to it on; then in that process's memory. Never argv, env or a file | A separate uid, or the process is non-dumpable (as task 26 V1 does for the engine) |
| WASM runner child (M2) | The script node's run token, in memory | The runner is non-dumpable from `execve` (root-owned, exec-only) and takes the token on an inherited descriptor (L1). Where it cannot be installed so, the project boundary only |

**X1: marking itself after `execve` is not enough.** For the second and third rows a separate uid is the first choice.
An interpreter-based component gets a separate uid or no secret. Without one (single-uid wheeld, the process backend), the process must be **non-dumpable from `execve` onward**. A
`PR_SET_DUMPABLE=0` made later leaves a window in which a same-uid sibling opens `/proc/<pid>/mem`, `environ` or a
pipe, or attaches with ptrace, and those handles keep working after the mark (adversary, run-verified).

- The kernel does this when the uid cannot read the executable: a **root-owned, exec-only (0711)** binary. This is an
  exception to §8.1's 0755 normalisation, for these files only. An interpreter-based component (node, python) cannot use
  this route, and neither can any binary in a directory agents can write. The WASM runner is our binary and is
  installed this way; where that is not possible it stays in the project-boundary-only row.
- **Precondition, asserted:** the component is spawned from a non-dumpable engine (task 26 V1). That is what closes the
  window between fork and exec. The engine checks its own dumpable flag at boot and refuses every S1 component if it is
  set.
- After start and before sending anything, the engine checks all three: the executable is root-owned and not readable by
  the runtime uid; `/proc/<pid>/environ` has `st_uid == 0`, which observes the kernel's non-dumpable state directly; and
  `TracerPid` in `/proc/<pid>/status` is 0.
- The secret then goes over an inherited pipe, never env or argv. This assumes the engine itself is non-dumpable
  (task 26 V1), since it holds the other end.
- If none of this can be met, **the component gets no secret** and fails with a named reason.
- Test: a sibling that opens `/proc/<pid>/mem` before the secret is sent reads nothing. Otherwise the component gets no
  secret, with a named reason.

**Store location (C8).** Project uids must read the store, so it must not loosen the host data dir: it lives outside the
directory holding `host.db` and host secrets. Where a platform gives one volume (Railway `/data`), it is a subdirectory,
and a test proves traversal grants nothing else: `host.db` is 0600 and no secret file is readable.

**Known gap, not changed by this task.** There is no per-node uid: until task 26 V3 an agent can read what the project
uid can read, including sibling nodes' credential dirs, with built-in providers as with installed ones. For interpreters Wheel
does not control (python, node and extension CLIs calling `wheel`), the run's token file is readable by the same uid
while the run lasts. That waits for task 26; **setting `WHEEL_SCRIPT_EXEC=trusted` is the operator accepting it.** The
WASM runner closes this gap only where it is installed root-owned and exec-only (X1). Scripts are trusted (Q16): **a script can read the project's secrets, and so can any agent allowed to write scripts**
(`may_write_scripts`, operator-set, default false). Morgan's assumption is that at most one or two agents have it.
Trusted mode refuses to start until the 070 precondition in §3.4 holds, per-node uids included.

### 8.3 Credential keys and vault rules

The rules are §4.5. A provider's names join the credential set, so auth detection and redaction apply. Two providers may
declare the same name. Declaring grants nothing: values arrive only over the node's own wires. No `fallback_vault`. Disabling a provider removes
its keys from the set; nothing is deleted. The builder stays on Claude.

**C4, task 15 policy (kept; approved by Morgan).** Claude subscription logins never go to a non-built-in provider.
No installed provider may declare
`CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN`, and the engine **never exports or serves** a Claude
subscription credential to an agent whose provider is not built-in, over `read` wires too: not by env, `secret
get`, fallback or a tool fill on its call. **This deliberately narrows task 31's `read` mode** for those agents.
sdk-core owns the kernel work, in M2; installed providers cannot ship without it.

- **What counts as one (adversary C4):** the **vault key** is `CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN`,
  whatever name `inject` gives it; **or** the value has the OAuth shape (`classify_token` says OAuth, an Anthropic
  `sk-ant-oat` value) under **any** key name. Both checks apply to env, `secret get`, fallback and tool fills. For the
  script-output masking of task 31, such a caller counts as unable to read these values.

### 8.4 Invariants

One process and one stdin writer per agent (the driver contract, unchanged); idle parking resumes with the full
credential environment (the registry resolves the same spec at every spawn); envelope escaping is applied by the engine
before the driver; secrets and prompts never on argv (manifest args are fixed strings); deny-by-default wires are
untouched.

**Resume across versions:** the session records the provider id and manifest hash. If it differs at resume, the engine
tries the resume; a failure is surfaced on the agent. Context is never discarded silently (Q9).

### 8.5 Other tests (QA assigns IDs)

Reserved names and claimed provider ids refused; node token gets 404 on every extension route and exit 3 from the CLI;
admin cannot enable a non-installed hash; a manifest with `probe` is refused; the extension child's env equals the
built-in child's env shape (no engine variables); no install script runs. Languages: task 30's R1 to R7 tests run
against an installed language of each shape; `wheel.call` is refused where the node has no wire. C4: no Claude
subscription credential reaches a non-built-in agent by env, `secret get`, fallback or tool fill, over a `read` wire
too, including renamed by `inject` and an OAuth token stored under another key.

### 8.6 What the review turns on

Either of these breaks (a) or (b): any path where board data, an agent or a node token can name a URL, fetch, enable or
write to the store or the root config; any load from a store that fails the precondition. An ApiToken that can fetch or
remove on hosted is the first of these (E1).

### 8.7 Conditions

| Id | Condition | Milestone | Section |
|---|---|---|---|
| C1 | Digest-list hash in `WHEEL_EXTENSIONS`; store unwritable by daemon, engine and agents, weakest item decides, else refuse (docker: `ST_RDONLY` and no `CAP_SYS_ADMIN`, checked) | M2, M3 | §8.1 |
| C3 | `engine_env` and `config_dir_env` reserved for that provider's agents only (correctness) | M2 | §4.5 |
| C4 | Claude subscription credentials withheld by vault key and token shape | M2 | §8.3 |
| S1 | A process holding secrets that are not the agent's own: separate uid or non-dumpable; secrets by descriptor | M5 | §8.2 |
| C6 | Rollback floor enforced, shared with task 31 D1 (data compatibility) | M0 release | §9 |
| C8 | Store location does not loosen the host data dir | M3 | §8.2 |
| W1 | wheeld reads the store path only from a root-owned config file; otherwise no installed extensions | M2 | §8.1 |
| A1 | Root install, remove, enable and disable: no user-writable config, env allowlist, writes only the store or the root config | M2 | §8.1 |
| W2 | `wheel.call` responses go to `wheel_alloc`, whole or `-4`; a call is never re-sent | M2 | §3.4 |
| W3 | `wheel.call` request is method, path, body only; strict path check; method allowlist | M2 | §3.4 |
| W4 | `wheel.call` pointers bounds-checked; request body cap | M2 | §3.4 |
| X1 | A secret-holding process without a separate uid is non-dumpable from `execve`, untraced, else gets no secret | M2 (runner), M5 | §8.2 |
| X2 | Root extension commands run from an installer-placed root-owned copy and refuse any binary that fails the C1 test; versioned store and config | M2 | §8.1 |
| E1 | Hosted fetch and remove accept an interactive Session only | M3 | §7.4 |
| L1 | Script callback token: per run, revoked at end, file only | M1a | §3.4 |
| L2 | Script call depth and concurrent-run caps (robustness) | M1a | §3.4 |
| L3 | Compile cache only root-owned, keyed by module sha256 | M2 | §3.4 |

Withdrawn by Morgan's ruling: C2 (unprivileged unpacker), C5 (consent text), C7 (revoke by hash), C9 and C10 (codec
ordering, dialer fills), the detect-only mode with its wording (L4), and, scripts being trusted, Q14's WASM runner
restrictions and gate exception.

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
| M1a | **Programs first:** task 30 M1 to M3 as task 30 defines them (language hook, engine-owned spawn, string config, web list, validate route), plus the script callback token with L1 and L2 (§3.4). Running a script needs `WHEEL_SCRIPT_EXEC=trusted`, not a task 26 sandbox, and that mode refuses until the engine uid split, including per-node uids, meets the 070 precondition (§3.4). | sdk-core, sdk-runtime, sdk-extensions, web, api |
| M1b | Providers: capability enforcement (§6.2); session ownership by provider id; registry-derived name sets; schema string; `providers` in engine info; web reads the list. | sdk-core, sdk-harness, sdk-runtime, web, api |
| M2 | The operator's declaration (file, then manifest), verifying loader, generic ACP provider, `WHEEL_EXTENSIONS`, behind the flag. **`languages` first** (both shapes, `wheel-wasm-run`, the two examples, `docs/EXTENSIONS.md`), then providers. Includes the digest list, the load precondition, the root config and `wheeld extension install`, `remove`, `enable` and `disable` (C1, W1, A1), per-provider reserved names (§4.5), C4's kernel withholding (sdk-core). Tested with `qa/harness/fake-acp`. Options to API and web. `EXT-SWAP-1`. CI checklist: build `greet-wasm` and check that the module exports `wheel_alloc` (its `build.rs` asks the linker for it; not yet proven). Also check that an oversize `req_len` is refused before any guest copy. **api:** `install.sh`, run as root, places the root-owned `wheeld` copy (X2) and refreshes it on each run; it is never in the self-updater's `bin_dir`. | sdk-core, sdk-extensions, sdk-harness, sdk-runtime, api |
| M3 | Host store and fetch, API routes, CLI, web; store location (C8); restart on enable and disable (hosted), `EXT-SWAP-2`; on wheeld the named error that points to sudo. | sdk-runtime, api, sdk-extensions, web |
| M4 | Engine call sites resolve codecs by name; WASM codec host with the §3.3 limits. | sdk-core, sdk-runtime, sdk-extensions |
| M5 | WASM-socket spike; call sites for dialers and listeners; component supervisor and frame protocol; per-node dialer choice. | sdk-runtime, sdk-extensions, sdk-core |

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
| Q10 | Wait for task 26 V3 before shipping installed providers on a shared host? | Do not block: only the deployment operator can install, and the flag is off. The project boundary is stated in §8.2. |
| Q11 | May an extension node read a vault (`inject` only)? | **Answered (Morgan): yes,** with its own adversary review; PM writes the contract row when it is proposed. |
| Q12 | Accept wasmtime as an engine dependency? | **Answered (Morgan): yes,** behind a Cargo feature, pinned (with a CVE watch). |
| Q13 | Which seam gets call sites first? | **Answered (Morgan): programs** (§3.4). "I'd like to (personally) build an extension that implements the wheel interpreter, which can either run within the extension code or be built as a CLI tool like python3 and node." |
| Q14 | May a WASM language pass task 26's script gate without Landlock? | **Withdrawn** (Q16): there is no sandbox gate to pass. |
| Q15 | Single-uid wheeld: detect-only opt-in? | **Superseded by Morgan's ruling:** not shipped. Root-owned store; a user-owned store gives no protection and is refused (§8.1). |
| Q16 | Are script runs confined to the script node's own wires? | **Answered (Morgan): scripts are trusted.** "Scripts are the black box, and you're right to be skeptical. I'm going to treat scripts as trusted, going under the assumption that max 1-2 agents will have write permissions to it." Not confined; no task 26 sandbox gate. Runs need `WHEEL_SCRIPT_EXEC=trusted`, and writing source needs `may_write_scripts`. The callback token is still scoped to the script node's wires, the normal wire model. Trusted mode refuses until the 070 precondition, per-node uids included, holds (§3.4). |
