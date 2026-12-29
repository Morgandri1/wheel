# wheel-core: the four primitives, and what is derived from them

Wheel is redesigned around **four primitives**. Everything else is derived, and
the derivation is in the type system rather than in a convention:

| primitive | what it is | trait | crate |
|-----------|------------|-------|-------|
| **Agent**  | an agnostic handle on any OpenAI-compatible source | `wheel_core::Agent` | `wheel-core` |
| **Socket** | any line of communication — a shell pipe, a TCP/UDP tunnel, a unix socket, an in-process channel | `wheel_core::Socket` | `wheel-core` |
| **Packet** | any finite, addressable piece of data | `wheel_core::Packet` | `wheel-core` |
| **Program** | any deterministic, authored compute object | `wheel_core::Program` | `wheel-core` |

`Socket` is a trait only: no network transport is bundled. The engine's own
implementation is an agent's message queue (`AgentMessages`, below).

The derived elements live behind the `full` feature (and its `derived`
sub-feature), so a build that only wants to move a `Packet` drags in no HTTP
client, no process spawner and no network stack:

| derived element | built from | trait |
|-----------------|-----------|-------|
| **Script**   | a `Program` plus authored identity | `wheel_core::Script` |
| **Endpoint** | a `SocketListener` plus a path/method/auth policy | `wheel_core::Endpoint` |
| **Database** | a `Packet` store with a running connector | `wheel_core::Database` |
| **Secrets**  | a `Packet` store whose values leave only in a permitted context | `wheel_core::SecretStore` |
| **Context**  | a `Packet` fed into an `Agent`'s prompt | `wheel_core::Context` |
| **Store**    | a `Packet` store, indexed | `wheel_core::Store` |

## The engine runs on extensions

Anything that can take a trait object does. Every function that needs an agent
takes an `Agent`; every function that needs a socket takes a `Socket`; every
function that needs a packet takes a `Packet`; every function that takes a
`Program` executes it immediately. Implementations are collected in one
`Extensions` registry (`wheel-core/src/registry.rs`) rather than reached
for as a concrete type, so a deployment adds its own by registering them.

Registration is **compile-time** today: `Extensions::builder().agent(...)` at
boot. This was a deliberate first step — it makes every seam real and exercised
without committing to an ABI. Because every lookup already goes through
`Arc<dyn Trait>`, adding a runtime `dlopen` loader later changes only how a
registration is produced, not how it is consumed.

## Feature layout

```
wheel-core    (traits + registry)     ← the four primitives
   |            default = []           → the 4 traits + the identity codec
   |            full                 → derived + http + process + net
wheel-board   (pure data, no I/O)     ← the board's canonical shapes
wheel-kernel  (infrastructure)        ← config, sqlite, vault, auth, events, caps, tools, mcp
wheel-std-extensions (the extensions Wheel ships with)
   |            supervisor            → the agent supervisor
   |            harness-claude         → the Claude Code harness
   |            builder                → the Workflow Builder
   |            full                  → all of the above
wheel-engine  (the control plane)     ← api + the host, on top of all of the above
```

The layering is one-directional and each layer is smaller than the one above:
`wheel-core` depends on no other Wheel crate; `wheel-board` depends only on
`wheel-core`; `wheel-kernel` depends on `wheel-board`; the extensions depend on
the kernel; and `wheel-engine` — the control plane — depends on all of them
and is the only crate a deployment talks to.

## Where the engine's existing machinery now lives

The redesign did not replace working code; it exposed it through the traits so
a caller can name the trait instead of the crate's concrete type. Each adapter
is in `crates/wheel-engine/src/adapters/`:

| adapter | primitive | backs | engine module it wraps |
|---------|-----------|-------|------------------------|
| `HarnessAgent` | `Agent` | a Claude/Codex child process | `harness` |
| `AgentMessages` | `Socket` | an agent's message queue | `db::messages`, `supervisor::deliver` |
| `EngineCodes` | `PacketCodec` | the `<AgentPrompt>` envelope | `wheel_board::Message::envelope` |
| `ScriptProgram` | `Script` | a `script` node | `db::tables`-adjacent script runner |
| `NodeEndpoint` / `Endpoints` | `Endpoint` | an `endpoint` node | `api::ingress` |
| `TableDatabase` / `Databases` | `Database` | a `table` node | `db::tables` |
| `VaultSecrets` / `Secrets` | `SecretStore` | a `vault` node | `vault` |
| `ContextDoc` / `ContextDocs` | `Context` | a `ctx` node | `wheel_board::preamble` |
| `ChestStore` / `Stores` | `Store` | a `chest` node | `chest_index` + `<data>/chest` |

`GET /v1/primitives` reports what a build carries, from this same registry.

## Invariants the redesign keeps

- **Secrets cannot leave the device in a context that does not permit it.**
  `SecretStore::reveal` *requires* a `SecretContext`, so "an agent read" is
  unrepresentable rather than merely forbidden. `SecretValue`'s `Display` and
  `Debug` print `«secret»`, so a secret that reaches a log line is not a secret
  that leaks.
- **The envelope still has one sink.** `EngineCodes` and `AgentMessages` both
  route through `Message::envelope`; ingress still reaches a child only through
  `messages::enqueue`. The escaping fix (finding 001, ADVERSARY 035) is
  inherited, not re-implemented.
- **A child still only starts through `child_command`** (F015). `CommandProgram`
  and `HarnessAgent` both `env_clear` and apply the same allowlist.
- **`deliver`, never `start`,** on every path that enqueues a message. The
  agent-socket adapter follows this.
- **A program is deterministic input-to-output.** `ProgramInput` carries
  everything a program sees (args, stdin, an explicit env, an optional packet),
  and a program answers only through its `ProgramOutcome`.
