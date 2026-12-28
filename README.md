# Wheel

They always say "don't reinvent the wheel" — sometimes you have to.

Wheel is a host-agnostic harness for running coding agents on a visual board.
Each project is a board of typed nodes (**agents**, contexts, tables, vaults,
endpoints, scripts, MCP servers, blob stores, tool imports) connected by
**wires**. An agent is an untrusted child process inside a sandbox. everything it may touch is mediated by wires the engine checks, never by the agent restraining itself.

Wheel is built on four primitives and a strict crate layering, so a
deployment can swap any implementation – agent source, sandbox backend,
identity provider, store without forking the parts that consume it. This
README documents that architecture: the primitives in `wheel-core`, the
extension system, the hosts that run projects, and the provider seams. For
running it, see [Quickstart](#quickstart) below and
[docs/SETUP.md](docs/SETUP.md) for everything else (source builds, tokens,
signup, reverse proxies, board authoring, OAuth sign-in).
[docs/PRIMITIVES.md](docs/PRIMITIVES.md) is the short version of the
primitives section.

## Quickstart

Wheel is source-available (PolyForm Noncommercial 1.0.0) — free to use,
modify, and share for any noncommercial purpose. The fastest way to get going
is Docker Engine + `git`, nothing else:

```bash
docker build -f docker/Dockerfile.wheeld -t wheeld .
docker run -d --name wheeld --stop-timeout 30 -v wheel-data:/data -p 127.0.0.1:8080:8080 wheeld
(umask 077; docker exec wheeld cat /data/operator-token > ~/.wheel-token)
export WHEEL_TOKEN_FILE=~/.wheel-token
```

That one container is `wheeld`: API + sandbox host + per-project engines in a
single process, with a SQLite store. Then drive it with that token:

```bash
wh() { local path=$1; shift
       curl -fsS -H @<(printf 'x-auth-token: %s\n' "$(cat "${WHEEL_TOKEN_FILE:-$HOME/.wheel/operator-token}")") \
            -H 'content-type: application/json' "http://127.0.0.1:8080$path" "$@"; }

P=$(wh /v1/projects -d '{"name":"hello"}' | jq -r .id)            # a project; its engine starts with it

wh /v1/projects/$P/board/apply -d '{"board": {
  "nodes": [ {"name": "keys",   "type": "vault", "config": {"keys": []}},
             {"name": "worker", "type": "agent", "config": {"harness": "claude", "system_prompt": "Be brief."}} ],
  "wires": [ {"from": "worker", "to": "keys", "type": "read"} ] }}'

id() { wh /v1/projects/$P/engine/v1/board | jq -r --arg n "$1" '.nodes[] | select(.name == $n) | .id'; }
printf '{"value":"%s"}' "$ANTHROPIC_API_KEY" | wh /v1/projects/$P/engine/v1/vault/$(id keys)/ANTHROPIC_API_KEY -X PUT -d @-
wh /v1/projects/$P/engine/v1/agents/$(id worker)/start -X POST
wh /v1/projects/$P/engine/v1/agents/$(id worker)/send -d '{"body": "Say hello."}'
wh "/v1/projects/$P/engine/v1/agents/$(id worker)/log?limit=50"
```

Want the board UI too? `WHEEL_API_URL=http://127.0.0.1:8080 npx wheel-web`
(needs Node 22+). Building `wheeld` from source instead needs Rust stable and
a C compiler: `cargo build --release -p wheeld`. Agents are Claude Code
processes — give them credentials through a **vault** node (one per account,
wired `read` to the agent) or the agent's Authenticate panel (in-browser
login, `claude setup-token`, or an API key). See
[docs/SETUP.md](docs/SETUP.md) and the [Providers](#providers) section below.

## The four primitives (`wheel-core`)

`wheel-core` is the lowest crate in the workspace: it depends on no other
Wheel crate, and everything else depends on it. It contains exactly the four
primitive traits, the two canonical scalars every layer agrees on
(`Timestamp`, SHA-256 hex digests), and the `Extensions` registry. The
traits are hand-written with boxed futures (`BoxFuture`) instead of
`async fn` or `async-trait`, so they stay object-safe: a caller holds
`Arc<dyn Agent>`, `&dyn Socket`, `&dyn Packet`, `Arc<dyn Program>` and never
names a concrete implementation.

| Primitive | Trait | What it is | Required surface |
|---|---|---|---|
| **Agent** | `wheel_core::Agent` | An agnostic handle on any OpenAI-compatible source | `source()`, `open(resume)`; `ask()` is a provided one-shot |
| **Socket** | `wheel_core::Socket` | Any line of communication — pipe, TCP/UDP, unix socket, in-process channel | `kind()`, `local_addr()`, `send()`, `recv()`, `close()` |
| **Packet** | `wheel_core::Packet` | Any finite, addressable piece of data | `from()`, `to()`, `body()`; `len()`/`digest()` are provided |
| **Program** | `wheel_core::Program` | Any deterministic, authored compute object | `language()`, `source()`, `run(input)`; `run_ok()` is provided |

### Agent

An `Agent` opens sessions against an `AgentSource` — a base URL, a model
name, and source-specific options, with an open-ended `kind` string
(`openai`, `anthropic`, `claude-cli`, `codex-cli`, `mock`, …). A session is
streaming, not request/response-per-call, because a coding agent needs both
shapes:

- `AgentSession::send(AgentTurn)` writes one turn (`role` is a free string —
  `system`/`user`/`assistant`/`tool` ship, sources may add their own);
- `next()` yields `AgentEvent`s in order — `Started`, `Delta`, `ToolCall`,
  `Complete` (the turn-complete signal, carrying cumulative `Usage`), then
  `Unknown` for lines the source emits that we don't model, and finally
  `Closed`;
- `interrupt()` cancels in-flight work without closing the session, and
  `close()` is idempotent.

Only `source()` and `open()` are required of an implementation; the default
`ask()` drives open → send → read-to-complete → close. An agent turn is
deliberately *not* a board message: a board message is a packet shape (body,
sender, delivery state, envelope); an agent turn is what a model source
consumes. Keeping them apart is what lets an `Agent` point at a source that
has never heard of Wheel.

### Socket

A `Socket` moves `EncodedPacket`s, never strings — a socket carries bytes
plus an address, and a `PacketCodec` owns what the bytes mean. Listening and
dialing are separate traits (`SocketListener::accept`, `SocketDialer::dial`)
because they are different capabilities; forcing every outbound socket to
implement `accept` would be wrong. `SocketKind` names the transports the
primitives know by name: `stdio`, `memory`, `pipe`, `tcp`, `udp`, `unix`.
A dropped `recv` future must not lose bytes — buffering lives in the adapter,
a rule the harness driver established first.

### Packet

A packet is finite (`body()`, `len()`), addressable (`from()`/`to()`), and
provable (`digest()` — lowercase-hex SHA-256, computed by every adapter
through the one `sha256_hex` so they agree byte-for-byte). Addresses are
opaque `{kind, value}` pairs compared only for equality, so a node UUID, a
unix path, and a `host:port` are all the same kind of thing; the kinds Wheel
itself uses are `node`, `socket`, `tcp`, `udp`, `unix`, `stdio`, `memory`,
and a deployment may invent more. `EncodedPacket` is the wire form (bytes +
addresses + carried digest, with `is_intact()` to refuse corruption), and a
`PacketCodec` turns a decoded `Packet` into one and back. The two codecs in
`wheel-core` (`JsonCodec`, `VecCodec`) are both the identity encoding — the
names document intent; `vec` is the one every registry carries by default.

### Program

A `Program` *executes immediately*: `run(ProgramInput)` is the trait's
primary method, not a separate compile-then-run pair — anything that is
given a program can run it. `ProgramInput` carries everything the program
sees (args, stdin, an explicit env, an optional packet) so the same input
yields the same output, and it answers only through `ProgramOutcome`
(exit code, stdout/stderr with truncation flags, timeout flag, parsed JSON
when the output was JSON). `ProgramSource` is inline source or a path, plus
an optional entry point.

### Derived elements (feature `full`)

Everything else is derived from the four, in the type system rather than by
convention. The derived traits live behind `wheel-core`'s `derived`
sub-feature (`full` turns it on), so a build that only moves packets drags
in no HTTP client, process spawner, or network stack:

| Derived | Trait | Built from | Board node |
|---|---|---|---|
| **Script** | `Script` | a `Program` plus authored identity (name, language, source) | `script` |
| **Endpoint** | `Endpoint` | a `SocketListener` plus a method/path/auth policy | `endpoint` |
| **Database** | `Database` | a packet store with a live connector (authored schema, rows over the trait) | `table` |
| **SecretStore** | `SecretStore` | a packet store whose values leave only into a permitted context | `vault` |
| **Context** | `Context` | a packet whose destination is an agent's prompt — static markdown, injectable as a preamble block | `ctx` |
| **Store** | `Store` | an indexed packet/blob store, key in, packet out | `chest` |

Two invariants are structural, not conventional. `SecretStore::reveal`
*requires* a `SecretContext` (`SpawnEnv`, `InboundAuth`, `CredentialFile`,
`Operator`), so "an agent reads a secret" is unrepresentable rather than
merely forbidden — and `SecretValue`'s `Display`/`Debug` print `«secret»`,
so a secret reaching a log line does not leak. And contexts are literally
packets (`Context::packet(to)`), so one can be wired to anything a packet
can. Each derived element is a facade: its methods are phrased in terms of a
primitive, so supplying a new primitive supplies every derived element built
on it.

The board has nine node types: the six above plus the **agent** node itself
(the primitive, long-lived), **`mcp`** and **`tool`** nodes (external
capability providers — see [Providers](#providers); they are board/kernel
features, not primitive-derived traits). Wires between nodes are
`read`/`write`/`send`, default-deny, and enforced identically by the API and
the engine. The engine exposes its existing machinery through these traits
in `crates/wheel-engine/src/adapters/` — `VaultSecrets`, `TableDatabase`,
`ChestStore`, `ContextDoc`, `NodeEndpoint`, `ScriptProgram`, `AgentMessages`
(a `Socket` whose `send` enqueues to an agent), `EngineCodes` (the
`<AgentPrompt>` envelope as a `PacketCodec`), and `HarnessAgent` (a CLI child
presented as an `Agent`).

## The extension system

"The engine runs on extensions" means two related things, and it is worth
keeping them separate because they are at different levels.

### 1. The `Extensions` registry (`wheel-core`)

Every primitive implementation a build carries is collected in one
`Extensions` registry (`crates/wheel-core/src/registry.rs`) and looked up by
name as a trait object, instead of being reached for as a concrete type at
each call site:

```rust
use std::sync::Arc;
use wheel_core::Extensions;
use wheel_std_extensions::adapters::socket::TcpDialer; // feature `adapters-net`

let extensions = Extensions::builder()
    .agent("openai", Arc::new(my_openai_agent))      // Arc<dyn Agent>
    .program("py", Arc::new(my_python_program))      // Arc<dyn Program>
    .dialer("tcp", Arc::new(TcpDialer))              // Arc<dyn SocketDialer>
    .build();

let reply = extensions.agent_for_source_kind("openai")
    .unwrap().ask(wheel_core::AgentTurn::user("hi")).await?;
```

Semantics worth knowing:

- **First registration of a name wins**, so a deployment's own implementation
  registered early is not silently overwritten by a bundled one registered
  later. Call order is the priority order.
- The **first registered agent/program becomes the default**;
  `agent_for_source_kind(kind)` finds the agent whose `AgentSource::kind`
  matches, falling back to the default (an unknown kind yields the default,
  not nothing). `program_for_language(lang)` finds a program by the language
  it reports — this is what a script runner asks instead of matching on
  `python3`/`node` itself.
- The registry is clonable (it is a set of `Arc`s) and always carries the
  `vec` identity codec. `Extensions::new()` starts with just that.
- Registration is **compile-time**, at boot, in code
  (`Extensions::builder().agent(...)`). There is deliberately no `dlopen`
  loader or stable plugin ABI yet: compile-time registration makes every
  seam real and exercised without committing to an ABI, and because every
  lookup already goes through `Arc<dyn Trait>`, a dynamic loader later
  changes only how a registration is produced, not how it is consumed.
- At runtime, `GET /v1/primitives` on an engine reports what the build
  actually carries — agent source kinds, program languages, codec and dialer
  names, and counts of databases/secrets/contexts/stores/endpoints — from
  this same registry (`EngineComponents::summary`), while `GET /v1/engine`
  reports protocol capabilities and advertised harnesses. The shipped
  engine's boot registry carries the `agent-prompt` envelope codec plus
  `tcp`/`unix` dialers; note that board *programs* are built per script node
  (`ScriptProgram` constructs its own `CommandProgram`), not pulled from the
  registry — a program with independent identity (a WASM runtime, a shared
  binary) is the thing you register.

### 2. Shipped extensions (`wheel-std-extensions`)

`wheel-std-extensions` is the crate of extensions Wheel ships with — the
behaviours an engine runs on, each behind its own feature so a deployment
that drives a different CLI does not compile the Claude harness:

| Feature | What it is |
|---|---|
| `supervisor` | The agent supervisor: one actor per agent node, owning its child process, message queue, idle parking, budgets, quota parking, credential refresh. Without it the engine serves a board and runs no agents. |
| `harness-claude` | The Claude Code harness: how the supervisor drives the `claude` CLI (argv, env, stdin encoding, stdout parsing, startup-failure classification). |
| `builder` | The Workflow Builder: a tool-less conversation that turns a request into a board proposal (`board/apply` + explicit user confirmation turns it into nodes). |
| `adapters-http` | `OpenAiAgent` — an `Agent` over any OpenAI-compatible HTTP source (see Providers). Pulls in `reqwest`. |
| `adapters-process` | `CommandProgram` — a `Program` that runs authored source through an interpreter/shell, with capped output, timeouts, and a private run directory. |
| `adapters-net` | `Socket` adapters: `MemorySocket`, `StreamSocket` (TCP/unix, one `WHEELP1` framing), `UdpSocketAdapter`, TCP/unix listeners and dialers. |
| `full` | All of the above — what `wheel-engine` and `wheeld` enable. |

The supervisor seam is separate from the registry: `Supervisor::new` defaults
to `ClaudeDriver`, and `Supervisor::with_harness(cfg, db, events,
Arc::new(my_harness))` takes any `harness::Harness` — that is how tests drive
the real spawn path against a fake binary, and how a deployment swaps the
delivery behaviour without forking the control plane. Likewise the kernel
defines small seams (`EngineControl` for the updater) that the extensions
implement, so layering stays one-directional:

```
wheel-core            traits + registry (depends on no Wheel crate)
   ↑
wheel-board           node/wire/message shapes, wire matrix (pure data, no I/O)
   ↑
wheel-kernel          config, sqlite, vault, auth, events, caps, tools, mcp, spawn
   ↑
wheel-std-extensions  supervisor, harnesses, builder, bundled adapters
wheel-engine          control plane (api + adapters) and host (below)
   ↑
wheel-api, wheel-cli, wheeld
```

Bundled *implementations* live in `wheel-std-extensions`, never in
`wheel-core`, because implementations pull dependencies and Cargo unifies
features workspace-wide: an HTTP client behind a `wheel-core` feature would
leak into every crate that merely names a `Packet` (it did, into
`wheel-cli`, which must never link one). `wheel-core`'s `http`/`process`/`net`
features are kept as empty markers so `features = ["full"]` still means what
it meant; the real gates are the `adapters-*` features above.

**Writing your own extension** needs nothing from `wheel-std-extensions`: it
is a crate that implements one or more of the four traits against
`wheel-core` (the traits need no dependencies) and registers the result at
boot. If your implementation needs an HTTP client or a process spawner, gate
those dependencies the same way the bundled adapters do.

## Hosts

"Host" has one precise meaning in Wheel: the **sandbox supervisor**
(`wheel-host`, absorbed into `wheel-engine` as its `host` module with its own
thin binary, `crates/wheel-engine/src/host_main.rs`). One host runs on the
engine machine, owns every project's sandbox, and is the only process that
holds engine secrets at runtime. It has **no public domain**: the API reaches
it over private networking with a bearer secret (`WHEEL_HOST_SECRET`, minimum
16 characters, constant-time compared and rate-limited on failure), and
nothing else may. The host refuses to boot if a public domain is attached
(Railway sets `RAILWAY_PUBLIC_DOMAIN` when one exists) unless
`ALLOW_PUBLIC_DOMAIN=1`. Its routes are `PUT|GET|DELETE
/host/v1/projects/{id}`, `POST .../start|stop|restart`, proxy routes for the
engine control plane and for public ingress (`/p/<project>/…`), an
authenticated `GET /host/v1/healthz` (which reports disk space — a full
volume must never again present as a sqlite mystery), and an unauthenticated
liveness `GET /healthz` for platform health checks. On boot it reconciles:
every project recorded as desired-running is brought back, bounded-concurrency,
while project routes answer 503 until it finishes. A project will not start
onto a volume below `DISK_FLOOR_MB` free.

Everything above the host talks to engines only through the host. The host's
backend is the **`Sandbox`** trait (`crates/wheel-engine/src/host/sandbox/`):
`provision` / `start` / `stop` / `restart` / `destroy` (all idempotent) /
`status` / `engine_base`, with per-project `Secrets` (engine secret + vault
key) that are never returned by any endpoint. `SANDBOX_BACKEND` selects the
implementation; nothing above the host knows which is in use:

| Backend | Setting | Isolation | Use |
|---|---|---|---|
| **Docker** | `SANDBOX_BACKEND=docker` (host default) | One container + volume per project (`wheel-p-<id>`, `wheel-p-<id>-data`), image from `ENGINE_IMAGE`, all capabilities dropped, `no-new-privileges`, memory/CPU/PID caps, **no published ports** — the engine is reachable only via the host, on the container network. | Local dev, any VM with a Docker daemon. |
| **Process** | `SANDBOX_BACKEND=process` | No container runtime (production on Railway has no Docker daemon): a dedicated unix uid *range* per project (`UID_RANGE_START`, default 20000; `UID_STRIDE`, default 64), 0700 data dir owned by that uid, rlimits, `env_clear` spawn, and the engine control plane on a pathname unix socket (`/run/wheel/<id>/engine.sock`, 0600, peer-credential checked) — never TCP, never abstract sockets, never secrets on argv. Must run as root to setuid/chown. Leftover processes from a previous engine are reaped before a start. | Multi-tenant production on one machine. |
| **External** | `SANDBOX_BACKEND=external` | **None.** Forwards to an already-running engine at `ENGINE_BASE_URL`; lifecycle calls are no-ops. Refuses to load unless `WHEEL_ENV=dev`. | Dev inner loop only (e.g. macOS, where the Docker bridge network is unreachable from a native host). |
| **Embedded** | wired directly by `wheeld`, not via `SANDBOX_BACKEND` | Each project's engine runs as a task *in the `wheeld` process*, on its own unix socket — same host proxy code path, deliberately no per-tenant OS isolation (one user, one machine). | The all-in-one `wheeld` binary. |

On the API side, the mirror seam is the **`Orchestrator`** trait in
`wheel-api` (same lifecycle shape), implemented by an HTTP client for
`wheel-host` (`HostClient`) and by a `NoopOrchestrator` in tests. The API
never talks to a container runtime or to an engine directly.

### Deployment shapes (hosts composed)

- **`wheeld` (all-in-one, local)** — `crates/wheeld`: API + host + engines in
  one executable, SQLite store, local accounts by default
  (`composed_env` defaults `AUTH_MODE=local`; an explicit env still wins),
  first boot writes an operator token (`~/.wheel/operator-token`,
  manageable afterwards with `wheeld token create|list|revoke`). This is the
  Docker image in the [Quickstart](#quickstart) and the shape for hacking on
  Wheel or running it for one person. Engines are embedded (above), stopped
  together on SIGTERM with a full agent drain — allow 30s.
- **Split (cloud)** — `wheel-api` (stateless, N replicas, Postgres) →
  `wheel-host` (single instance, `process` backend) → one `wheel-engine`
  process per project inside its sandbox; the board UI (`web/`, Next.js) is a
  separate deployment that reaches the API server-side. The host is the
  security boundary: private networking + bearer only. Images:
  `docker/Dockerfile.api`, `docker/Dockerfile.host`; Railway settings in
  `infra/railway/`, a VM/VPS kit in `infra/vps/`, local compose in
  `infra/docker-compose.yml`. See [docs/SETUP.md](docs/SETUP.md#on-your-own-cloud).
- **Library embedding** — an engine is a library (`wheel_engine::serve`,
  `serve_until` for an embedder that owns shutdown) and a host is a library
  (`wheel_engine::host::serve` / `serve_on`), so `wheeld` is a composition of
  the shipped pieces, not a fourth implementation.

## Providers

"Provider" is not one trait in Wheel — it is the name for each place a
deployment chooses an external system behind a seam. There are four, and
they compose independently.

### Agent providers

Two distinct layers, and conflating them is the easiest way to misread the
codebase:

1. **Board agent harnesses** (`wheel_board::Harness`, driven by the
   supervisor). The full build runs **Claude and Codex through ACP**, using
   the official `agent-client-protocol` SDK and separately installed adapters.
   `DriverRegistry` selects a `HarnessDriver` per node; each `DriverSession`
   owns its transport and process. The supervisor handles delivery and lifecycle
   without parsing a CLI-specific protocol. Builds without `harness-acp` retain
   the direct Claude driver. `GET /v1/engine` advertises the running registry,
   and board application validates against that engine's capabilities.
2. **`wheel_core::Agent` providers** (library-level, registered in
   `Extensions`). `OpenAiAgent` (`adapters-http`) speaks to any base URL
   that serves `/chat/completions` — OpenAI, a local llama.cpp server, a
   gateway — and translates the Anthropic Messages shape when the source
   kind is `anthropic`; its session is stateless server-side, with the
   conversation held client-side. The engine's `HarnessAgent` adapter
   presents a CLI child process as an `Agent` for turn-scoped use (the
   Workflow Builder's shape). Neither is selectable as a board node's
   `harness` today — board agents go through layer 1; you register layer-2
   agents yourself when embedding the primitives.

**Agent credentials** are provider keys and logins, delivered only through
wires: a **vault** node per account (values write-only through the API,
encrypted at rest, exported into a child's environment at spawn or written as
a credential file — never readable by the agent as a `get`), or the agent's
own stored credential (in-browser paste-code OAuth for Claude, `claude
setup-token`, or a pasted provider API key: `ANTHROPIC_API_KEY` for Claude,
`CODEX_API_KEY` for Codex, or an imported Codex ChatGPT `auth.json`). On the cloud host, per-project
harness-auth policy (`api-key-only` by default, `oauth-token` only for
projects on the host's allowlist) decides whether OAuth credentials may run
at all; self-hosted `wheeld` keeps the permissive default. Details:
[docs/SETUP.md](docs/SETUP.md#signing-an-agent-in-with-oauth-instead-of-an-api-key).

### Identity providers (`wheel-api`, `AUTH_MODE`)

Both modes converge on the same `AuthUser`/`ProjectScope` extractors, so
swapping providers is configuration, not a rewrite:

- **`local`** — the built-in provider: users in the API's own database,
  argon2id password hashes, API-issued HS256 session JWTs
  (`POST /v1/auth/signup|login|logout`, `GET /v1/auth/me`, authenticated
  password change). `wheeld` defaults to this mode. Signup policy is
  `WHEEL_SIGNUP=open|closed` (closed by default; the owner adds accounts
  with `POST /v1/auth/users`).
- **`jwks`** — external: RS256 tokens verified against a provider's JWKS
  and issuer — Clerk, Privy, or any OIDC-style issuer (`CLERK_JWKS_URL` /
  `CLERK_ISSUER` / optional `CLERK_AZP`, names kept from the original
  integration). Local-auth routes 404 in this mode so a swap cannot leave a
  bypass behind.

Either way, long-lived **`wht_` API tokens** authenticate the same way
(minted over HTTP, or by `wheeld token create` against a local install), and
project membership tiers (`guest` < `prompter` < `admin`) are resolved
identically downstream. A dev-only HS256 bypass (`AUTH_DEV_SECRET`) exists
for local testing and **refuses to boot** unless `WHEEL_ENV=dev`. In
production `AUTH_MODE` must be set explicitly — unset is a boot failure, not
a guess.

### Store providers

Selected by URL scheme, with the driver itself a compile-time choice:

- **API store** (`STORE`, or `DATABASE_URL`): `postgres://…` for the deployed
  API (shared by N replicas; time arithmetic runs on the database clock) or
  `sqlite://…` for a local install (one writer, nothing to install — what
  `wheeld` uses). The build must carry the matching feature: `sqlite` is the
  default, `postgres` is opt-in (`docker/Dockerfile.api` enables it; a build
  without it refuses a `postgres://` URL at boot and says why). The two
  dialects share most SQL; `Db::pick` marks the few statements that genuinely
  differ, and a parity suite pins them together.
- **Engine store** (per project): always SQLite (`rusqlite`, bundled) — one
  database holding board, messages, table-node data (`t_<name>`), vault
  ciphertext and the chest index, with blob content on disk under
  `<data>/chest/<node_id>/`. The host keeps its own small SQLite store
  (`host.db`) for project records and uid allocations; `wheel-sqlite` is the
  shared connection discipline both use.

### Capability providers (board `tool` / `mcp` nodes)

Beyond agents, a board can wire in external capabilities, both gated by the
same wire matrix (`agent → tool/mcp` is `read`-only):

- **`tool`** nodes import an HTTP API description — OpenAPI, Swagger 2,
  Postman, Insomnia, or manual — into callable operations. Each parameter
  is filled by a declared source: the **agent**, a **static** value, a
  **vault** reference, or **hidden**. Imports and calls are schema-validated
  engine-side; the SSRF policy for tool targets is enforced in the kernel.
- **`mcp`** nodes attach an MCP server (`stdio` command or HTTP URL) to a
  wired agent, configured by the engine from the board.

## Repository layout

```
crates/
  wheel-core/             the four primitives + Extensions registry (traits only)
  wheel-board/            canonical board shapes: Node, Wire, Message, wire matrix
  wheel-kernel/           engine infrastructure: config, sqlite, vault, auth,
                          events, caps, tools, mcp, spawn, update seams
  wheel-std-extensions/   shipped extensions: supervisor, harnesses, builder,
                          bundled Agent/Program/Socket adapters (one feature each)
  wheel-engine/           per-project engine (control plane + primitive adapters)
                          and the sandbox host — binaries: wheel-engine, wheel-host
  wheel-api/              api.wheel.dev: auth, projects, proxy to the host
  wheeld/                 the all-in-one daemon: API + host + embedded engines
  wheel-cli/              the `wheel` binary agents/scripts call inside a sandbox
  wheel-sqlite/           shared sqlite connection discipline (engine + host)
web/                      Next.js board UI (separate deployment)
docker/                   Dockerfile.wheeld / .host / .api / .web / .test
infra/                    compose stacks, Railway settings, VPS kit
docs/                     PRIMITIVES, ARCHITECTURE, PROTOCOL, API, SETUP, TESTPLAN
qa/  redteam/             acceptance suites; threat model and findings
```

## Development

Wheel develops itself — there is a cloud board (template in
[docs/WHEEL-ON-WHEEL.md](docs/WHEEL-ON-WHEEL.md)) that handles each moving
piece separately so agents can figure out what they need and build it
themselves. To contribute by hand, clone the repo and work in `crates/`,
`web/`, or `docker/`:

```bash
make check          # the merge gate: fmt, clippy, Rust + web tests, QA suites
make check-strict   # CI gate: coverage enforced (≥90% lines, per crate/package)
make test-rust      # cargo test --workspace, via the QA runner
cargo build --release -p wheeld   # the all-in-one binary
```

For agents (and humans maintaining the contracts): `docs/ARCHITECTURE.md` is
the shared contract every team builds against — read it first;
`docs/PROTOCOL.md` is the engine control plane + `wheel` CLI;
`docs/API.md` is the API; `docs/TESTPLAN.md` is acceptance criteria;
`redteam/` is the threat model and findings.

## License and disclaimer

Wheel is source-available under the **PolyForm Noncommercial License 1.0.0**
(see [LICENSE](LICENSE)) — free to use, modify, and share for any
noncommercial purpose.

Wheel is independent, original work. It shares no code, assets, copy,
designs, or other protected material with any other product, and it wasn't
built using anyone's confidential or proprietary information.

Ideas aren't property; expression is. Wheel is my own expression of ideas
that are common to this category of tooling. If you think otherwise, the
contact address is in the LICENSE — put it in writing.
