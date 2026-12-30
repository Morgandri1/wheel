# Writing a Wheel extension

> **Not built yet.** No released engine loads extensions. This page describes the design in
> [the model-providers plan](plans/model-providers.md) so that authors can start. Each part names the milestone that
> delivers it. Where something is **open** or **proposed**, do not rely on it.

| Milestone | What you get |
|---|---|
| M0 | The `register` entry point and the registry |
| M1a | Script languages (`Program`) actually run |
| M1b | Agents and model providers actually run |
| M1c | Node types |
| M2 | Install and build on your own machine (`wheeld`) |
| M3 | Install and build on a hosted deployment; API, CLI and web |
| M4, M5 | Codecs; dialers and listeners |

## 1. What an extension is

A Wheel project is a **board** of nodes joined by wires. A wire is a permission: a node can act only on what it is wired to.
Each project has its own **engine**, on a host that an **operator** administers.

An extension is a **Rust crate**, installed from a git repository at one commit, and **compiled into the engine** of the
projects that enable it. Nothing is loaded into a running engine: changing a project's extensions builds an engine binary
(unless one is cached) and restarts that engine once.

**An extension is trusted like the engine.** It runs inside the engine process and can read the vault key, every vault
value, the database and the agents' messages. Wheel does not contain it. Its `build.rs` and proc
macros also run on the host while it builds. The operator is told this again by `install`'s confirmation text and by the
web enable dialog.

## 2. The crate

- One package with a library target, at the root of the repository.
- The package name is the extension's id: `^[a-z][a-z0-9-]{0,62}$`, and not `wheel-core`, `wheel-engine`, `wheeld`,
  `resolve`, `claude`, `codex` or a built-in node type name.
- It depends on `wheel-core` like this:

```toml
[dependencies]
wheel-core = { git = "https://github.com/Morgandri1/wheel", version = "0.1" }
```

Depend on it by git URL as above: Wheel substitutes its local copy and does not fetch the repository. When Wheel builds
your crate, it uses that copy. If your version requirement does not accept it, the
build fails with `wheel_core_mismatch` and names both versions. While `wheel-core` is 0.x, a change to its traits raises
the minor version.

- **Commit your `Cargo.lock`.** A crate without one, or with a stale one, is refused. Every `build.rs` and proc macro in
  your dependencies runs on the host, so the whole graph is pinned.
- **Your lock must agree with Wheel's.** The build keeps every version in your lock and in Wheel's, and one program can hold
  only one version of each compatible package. If you lock `serde 1.0.2` and Wheel locks `1.0.3`, the build fails with
  `lock_conflict`. Start from Wheel's lock, which Cargo then keeps for the packages you share:

```sh
cp /path/to/wheel/Cargo.lock .   # from the Wheel version you target
cargo build                      # drops unused entries and adds yours; do not run `cargo update`
git add Cargo.lock
```

  Another extension in the same project must agree with you too. When a Wheel update moves a shared dependency, do this
  again and publish a new commit.
- **Every other dependency comes from crates.io.** A git dependency is refused (`source_refused`).
- **Do not commit `.cargo/config`, `.cargo/config.toml`, `rust-toolchain` or `rust-toolchain.toml`**, anywhere in your
  repository. A crate holding one is refused (`source_refused`). Such files in your dependencies are ignored.

## 3. The entry point (M0)

One public function at the crate root:

```rust
use std::sync::Arc;
use wheel_core::{Extensions, RegistryError};

pub fn register(ext: &mut Extensions) -> Result<(), RegistryError> {
    ext.register_program("greet", Arc::new(Greet))?;
    Ok(())
}
```

| Method | Trait | Gives the board | Runs from |
|---|---|---|---|
| `register_program` | `Program` | a Script-node language | M1a |
| `register_agent` | `agent::Agent` | an agent source | M1b |
| `register_provider` (not defined yet) | `Provider` (not defined yet) | a model provider with its agents | M1b |
| `register_node_type` (not defined yet) | `NodeTypeHandler` | a new kind of node | M1c |
| `register_codec` | `PacketCodec` | a packet codec | M4 |
| `register_dialer`, `register_listener` | `SocketDialer`, `SocketListener` | a transport | M5 |

**A registration does nothing until the engine calls it**, and today it calls none of them.

Rules:

- A name can be taken once. A clash with a built-in or another extension fails the build and names both.
- `register` runs when the engine starts, and once during the build as a self-check. It only registers: **no IO, no
  threads, no environment reads**. Return `RegistryError::failed("why")` if you cannot register.
- You cannot replace the message envelope, wire checks, authentication or redaction. There is no seam for them.

## 4. Programs: a Script language

[`examples/extensions/greet-program`](../examples/extensions/greet-program/) is the smallest one.

```rust
impl Program for Greet {
    fn language(&self) -> &str { "greet" }
    fn source(&self) -> Option<&ProgramSource> { None }
    fn run<'a>(&'a self, input: ProgramInput)
        -> BoxFuture<'a, Result<ProgramOutcome, ProgramError>> { /* ... */ }
}
```

One instance serves the whole engine, while source belongs to each Script node.

**Planned, and it changes your code (M1a, not built):**

- **The node's source** arrives as `input.source`. The example reads `input.stdin` for now.
- **`run` takes a second argument**, a context beside the input, holding a board handle limited to the Script node's wires and
  the engine handle for processes. Neither exists yet.

**Your program gets no vault value from a `read` wire.** Its Script node's secrets arrive only over an `inject` wire, as the
keys the user selected and consented to in a signed-in session. A node with a vault wire cannot be switched to your
language. A language registered as a plain command line runs in its own process and follows the built-in script rules.

Script runs are **trusted**. They need the operator's `WHEEL_SCRIPT_EXEC=trusted`, and only agents with
`may_write_scripts` (operator-set, off by default) may edit source. That source is written by an agent, so treat it as
hostile to your interpreter:

- an in-process panic, loop or runaway allocation is the **engine's**, and the vault key is in the same process;
- so run source in a child process, or in an embedded runtime with memory and time limits;
- **start every child through the engine handle** (M1a). It clears the environment, runs the child as the node's user and
  can kill it. A process you start yourself runs as the engine, with the engine's environment and access to the database and
  vault key. You take no `wheel-kernel` dependency.

A language that is just a command line (like `python3`) needs no code: task 30's data-only registration covers it.

### 4.1 Embedding a runtime

[`examples/extensions/greet-wasm`](../examples/extensions/greet-wasm/) runs a WebAssembly guest on `wasmi` inside the
program, with no imports, a 64 KiB memory cap and a fuel limit. Wheel has no WASM runner of its own. If your crate lets
guests call the board, the plan's Appendix A suggests a call shape, so guests can move between such crates.

## 5. Agents

[`examples/extensions/greet-agent`](../examples/extensions/greet-agent/) answers every turn itself.

- `Agent::open(resume)` returns an `AgentSession`.
- `next` returns `Started` first. After `send`, it returns any `Delta` and `ToolCall` events and then `Complete`.
  `Closed` is last.
- `ask` comes for free and is a convenient test.

**Today `open` gets no context**: no credential, private directory, system prompt or wired context. So an agent crate
cannot yet use a node's vault values or the board's instructions. Do not work around this with your own keys in
process-wide state: every agent in the project would share them.

**Planned (M1b, not built; names may still change).** You will register a `Provider`: a `spec()` and an
`open(SessionContext)` that returns an `AgentSession`. `Agent::open(resume)` stays as it is. The context carries, for that
agent:

- node id and name, run id, resume id, model, system prompt (also as a file), MCP servers;
- cwd, config directory and `TMPDIR`;
- your credential environment, already filtered. Do not filter it again;
- the **engine handle**, `NodeHost`. Start and stop child processes, and read or write the config directory, through it.
  You must: a process you start yourself runs as the engine, and your agent's config directory is closed to the engine.
  Dropping a process it gave you kills the whole group. One session has one live process. What you read from the config
  directory is written by the agent's side, so do not trust it.

Events gain `RateLimited`, `ForeignSession` (output for another session id), `Log` (your tool's stderr, redacted by the
engine) and a `failure` on `Complete` and `Closed`: not logged in, resume rejected, misconfigured, or other. `AgentEvent` will be
`#[non_exhaustive]`, so match it with a `_` arm.

When you write one:

- report cost and turns as totals **for this child process only**, from zero. If your tool restores its total on resume, subtract it.
  Never take the amount to subtract from a file the agent can write. A total that goes down is ignored;
- `open` returns once your process is started, and fails only if it could not be. Report a failed handshake as `Closed`;
- report `Misconfigured` only for a configuration error you positively recognise: the engine keeps the stored session for it,
  so as a catch-all it would retry a dead session for ever. Report anything you do not recognise, a crash included, as
  `Other`. Report `ResumeRejected` if you can tell the session is gone. Never start a fresh session in its place: when a
  session being resumed closes before `Started`, the engine clears it itself, except for `Misconfigured`;
- `next` must be safe to cancel. `interrupt` may end the session (the engine reopens it with the resume id). `close` asks
  the process group to stop, waits, then kills it;
- `ToolCall` and `Delta` events are only shown to people. The engine runs no tool because you reported it;
- `wheel-core` will export a **conformance kit** (one-line framing, session id match, turn completion). Run it in your
  tests.

A provider's credentials come from a **vault** wired to the node. In v1 there is no login trait, so no login flow, no `fallback_vault` and no
background credential refresh.

If your provider runs an agent program, your crate does not ship it: the operator installs it at a pinned version, and a
hosted engine refuses a copy that an agent could write. Each node has a config directory per provider, and a session is never
resumed under a different provider.

**Claude subscription logins are never given to an extension's agents**, under any variable name. Use an API key.

## 6. Node types (M1c)

> Not built, and the types below do not exist. There is no example crate yet.

A node type is something new to put on the board, such as a queue. You declare its settings, which wires it may have, and
what happens when a wired node uses it.

```rust
ext.register_node_type(NodeTypeDecl {
    name: "acme.queue",                 // <your extension id>.<kind>
    config_schema,                      // JSON Schema, allowed keywords below
    wires: vec![WireDecl::from_builtin("agent", WireType::Write)],
    handler: Arc::new(Queue),
})?;
```

The kind is `^[a-z0-9][a-z0-9-]{0,31}$`. You can declare types only under your own id.

### 6.1 Wires

Everything is denied unless a cell allows it. You may add cells with at least one end on your own types; the other end is
your own type or a built-in. Each is `read`, `write` or `send`, except that the only cell to a vault is `inject`. A cell
that breaks one of these fails the build:

- between two built-in types, or involving another extension's type;
- reading or writing a vault, wiring to an endpoint, or a `vault`, `table`, `chest` or `mcp` node as the source.

Cells are fixed data. The engine checks the wire. **Your handler never decides whether a wire or a caller is allowed**, and
never sees a call that is not; the engine tells you who called and over which wire.

Wires from your node to a vault, or that manage an agent, are made only by a user, in the UI or API, with confirmation.
For a vault wire the user confirms the vault and the exact keys by name, and again to add keys.
Board apply refuses them (`wire_needs_user`), whether or not `allow_wire` is set, and so does `grant`. An agent can place
your node only if you declare it placeable and it has no such cell. On a hosted deployment, making such a wire takes a
`wheel login` or UI session signed in within the last hour: an API token is refused. On `wheeld` your own token is the only
credential and makes these wires, so do not put it in a vault: an agent reading that vault could make them too.

A node with an `inject` wire can answer agents like any other: what it returns is the point of it, as with a tool node.
The engine masks your node's vault values in what it outputs, which catches accidents and is not containment, so do not
return a secret. A node an agent created takes no vault wire.

**Prompting an agent.** Your node may send an agent a message if you build that in. The user wires your node to the agent
with `send`, an ordinary wire, and the message arrives as `type="extension"` with your node type.

**Secrets come by `inject` only.** Your handler gets the keys the user selected on the wire, at call time. There is no vault
read, no `secret_get`, no vault handle and no secret store of your own. That is what the API offers, not a sandbox: your code
runs in the engine process.

**Credentials in settings** are vault references, never values. Mark the field with `x-wheel-vault-ref: true`; the engine
resolves it only over your node's own `inject` wire.

**Schema keywords are an allowlist**, from JSON Schema 2020-12: `type`, `properties`, `required`, `items`, `prefixItems`,
`enum`, `const`, `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `minLength`, `maxLength`, `pattern`,
`minItems`, `maxItems`, `uniqueItems`, `additionalProperties`, `format` (not enforced), `title`, `description`, `default`,
`examples`, `oneOf`, `anyOf`, `allOf`, `not`, `$defs`, `definitions`, `$schema` (a string, never fetched), `$ref` and
`x-wheel-vault-ref`. A `$ref` must be local (`#`, `#/$defs/…` or `#/definitions/…`). A schema with anything else is refused
at registration. A `pattern` runs on a linear-time engine, so it has no lookaround or backreferences, and is at most
1,024 bytes; nesting through `$ref`, `oneOf`, `anyOf`, `allOf` and `not` is at most 32 deep.

A message your node
sends reaches the agent as `type="extension"` with your node type; you cannot set either.

### 6.2 The handler

| A wired node does | Needs | Your method |
|---|---|---|
| `wheel read`, `wheel ls` | `read` | `read`, `ls` |
| `wheel write`, `wheel rm` | `write` | `write`, `rm` |
| `wheel msg` | `send` | `msg` |
| `wheel tool ls`, `wheel tool call` | `read` | `tool_list`, `tool_call` |

`msg`, `tool_call` and `action` are **async** (they return a `BoxFuture`) and are given the engine handle, so they can
start a process and wait for it. The other methods, and the store they use, are **synchronous**. `turn_settled` and
`may_deliver`, with `action`, are for nodes that drive an agent in a loop. The first two run inside the engine's database
transaction: do no I/O and start no process there. `may_deliver` can only read.

You change stored data in a transaction, `store.with_txn(..)`. Sending a message and publishing state are part of it, so
they happen only if it commits. Do not nest transactions (`StoreError::Nested`), and read state again after an `.await`. An
`action` can be cancelled at any `.await`: make it safe to run again from what is stored. Blobs are not part of a
transaction: write the blob first, then record its key.

The same calls arrive from agents' MCP tools. Implement what makes sense; the rest answer `405 verb_not_supported`.

Through the context the engine passes you:

- **settings and caller.** The caller's identity comes from the engine;
- **storage:** keys with JSON values, and blobs, private to the node. You get no paths and no database, and anything kept
  elsewhere is lost or shared between nodes. One handler instance serves every node of the type, so keep nothing per node in
  it;
- **sending a message** to an agent your node has a `send` wire to. It is from your node; you cannot set another sender;
- **publishing state** for the board. No secrets in it, or in settings.

A reply can hand an agent whatever your node can reach through its other wires. Return only what a caller of that wire
should see, and treat every input as written by a hostile agent. A panic fails that call; your code shares the engine's
process.

**Limits.** A call times out after 30 s unless your type asks for longer, up to 300 s. Stored values are at most 1 MiB,
blobs 50 MiB, and 512 MiB per node in total. `node.state` is at most 64 KiB serialized (`state_too_large`).

### 6.3 When your extension is disabled

The node, its wires, settings and stored data stay, but its wires grant nothing. It shows `extension_disabled` and calls answer
`409 node_type_unavailable`. Messages it had queued are marked consumed with the error
`sender_disabled` and are not sent later. Enabling you again restores it, if the stored settings still pass your schema; otherwise it
shows `config_invalid`. So keep new versions accepting old settings. If a new version drops a wire cell, existing wires of
that kind stop working but are not deleted.

## 7. Testing locally

The examples need the registry from task 30 M0, which is **not on `main` yet**. With a Wheel checkout that has it:

```sh
cargo test --config 'patch."https://github.com/Morgandri1/wheel".wheel-core.path="/path/to/wheel/crates/wheel-core"'
```

Test that `register` succeeds into a fresh registry and that what you registered answers:

```rust
let mut ext = wheel_core::Extensions::new();
ext.install("my-crate", register).unwrap();
assert!(ext.program_for_language("greet").is_some());
```

To try it inside a real engine, build a binary of your own, as Wheel's build does:

```rust
fn main() -> std::process::ExitCode {
    wheel_engine::EngineBuilder::default()
        .extension("greet-program", greet_program::register)
        .run()
}
```

**The examples have never been compiled**, so they carry no `Cargo.lock` yet; your crate needs one.

## 8. Publishing and pinning

Push your crate to an `https` git URL. The operator installs **one full 40-character commit**, never a branch or tag, and
that choice is the trust decision. A new version is a new commit to install and enable. Private repositories are not
supported in v1.

## 9. What the operator runs

On your own machine (M2):

```sh
sudo /usr/local/libexec/wheel/wheeld extension install <git url> --rev <commit>
sudo /usr/local/libexec/wheel/wheeld extension enable <id>@<commit> --project <id>
sudo /usr/local/libexec/wheel/wheeld extension disable <id> --project <id>
sudo /usr/local/libexec/wheel/wheeld extension remove <id>@<commit>
```

- `sudo` is what keeps your agents, which run as you, from editing what gets built and run. Use the root-owned copy of
  `wheeld` that the installer places (the path is an example).
- Building needs a Rust toolchain that is **owned by root** and named in the root-owned config. A rustup install in your
  home directory is refused: your agents can write it.

On a hosted deployment (M3):

```sh
wheel extension ls [--project <id>]
wheel extension show <id>[@<commit>]
wheel extension install <git url> --rev <commit>     # operator, signed in with `wheel login`
wheel extension enable  <id>@<commit> --project <id> # project admin, signed in
wheel extension disable <id> --project <id>
wheel extension rm <id>@<commit>                     # operator; refused while enabled
```

Agents, scripts and node tokens can do none of this, and importing a board never does.

Enabling and disabling start builds, so on a hosted deployment they also need a `wheel login` session, not an API token, signed in within the last hour (install and `rm` too). The server needs to know when you signed in: use `local` auth,
or an identity provider that puts `auth_time` in its tokens; otherwise these are refused with `auth_time_unavailable`.
On your own machine, a Wheel self-update cannot rebuild by itself: your extensions stay on the old engine until you rebuild
with `sudo`.

**What happens then.** Install fetches the commit and vendors what your `Cargo.lock` lists; it runs no code. Enable builds the
engine for the project's set, without network access, as a user with no secrets. The project shows `building`, finishes the
running turn and restarts once. Projects with the same set share one binary. When Wheel updates, each set is rebuilt. A
build over 30 minutes, 8 GiB of memory or 20 GiB of disk is killed (the host's defaults, four jobs), and the old engine stays.

## 10. When something fails

Only the codes in `code` are fixed by the plan.

| What you see | Cause | What to do |
|---|---|---|
| `rev_not_found`, `not_a_crate` | Wrong commit, or no package at the root | Check the URL and commit |
| `no_lockfile` | No committed `Cargo.lock`, or it is out of date | Run `cargo generate-lockfile`, commit it, install the new commit |
| `wheel_core_mismatch` | Your `wheel-core` requirement does not accept the host's | Update the requirement and code, push, install the new commit |
| `lock_conflict` | Your locked versions differ from Wheel's or another enabled extension's | Rebuild your lock from Wheel's (section 2) and publish a new commit |
| `source_refused` | A source that is not allowed, or a Cargo or toolchain config file | Use `https` and crates.io; remove the file |
| `extension_build_failed` | It does not compile, a name is taken, or a limit was hit. The log's end is shown; the old engine keeps running | Fix, push, install the new commit |
| `extension_engine_stale` | It no longer builds with the updated Wheel; the project stays on the old binary | As above |
| `409 provider_unavailable` | The agent's provider is not in this engine | Enable the extension |
| `409 extensions_managed_by_root` | `wheeld` takes these commands only with `sudo` | Use the command named |
