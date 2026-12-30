# Task 32: extension-loaded model providers

Primary editor: sdk-extensions. Status: **revision 2, to Morgan's correction and sdk's rulings on it; adversary to review
the delta. No code.**

**Decided (Morgan, via PM):** extensions are compiled in and take effect by an engine restart, and crates can declare new
node types.

**Correction (Morgan, via PM), verbatim:** "Incorrect implementation. An extension is a rust crate that is installed from
GitHub or a similar source, then loaded. That rust crate can export any of the previously mentioned capabilities (the
attributes of the Extensions registry)."

**Trust ruling (Morgan, via PM), still in force:** "This isn't production code, it's my personal sandbox. Give extensions
full purview. Extensions are treated as trusted code. Agents are the only thing untrusted in any given project. Isolating
the agents from being able to directly read secrets or edit extension binary is the only things I care about right now."

Revision 1 (manifest, archives, per-platform artifacts, node/binary/WASM runtimes, no native code in the engine) is
withdrawn. It is in git history up to 4c067873.

Base: `main` 257b727a. Builds on task 30 M0 (`sdk-core/t30-m0` c3f3f75, `sdk-runtime/t30-m0` 61a18124; **not on main**),
task 31 (`sdk/vault-broker-plan` 0f26981), task 28 (`sdk/releases-flags-plan`) and the engine uid split
(`sdk/engine-uid-split-plan`).

§6.1, §6.2 and §6.4 are sdk-harness's text. §4 began as sdk-core's and §7.4 as api's; both are **edited here for the new
format without their owners' review yet**.

## 1. Goals and non-goals

Goals:
1. An extension is a Rust crate, fetched from a git URL at a pinned commit, that registers implementations into
   `wheel_core::Extensions`: agents, programs, codecs, listeners, dialers, (new) model providers and (new) node types (§12).
2. Claude and Codex are built-in providers in the same registry, with no behaviour change.
3. The operator installs crates; a project admin enables them per project.
4. **Hot-swappable:** changing a project's set takes a build (unless cached) and **one restart of that project's engine**,
   with no edit to Wheel's source.

Non-goals (v1):
- Dynamic loading: considered and rejected (§3.3). No `dlopen`.
- A seam for replacing envelope framing and escaping, wire enforcement, auth or redaction. An extension is trusted code and
  *could* subvert them; there is no registry seam that invites it.
- A marketplace, search, automatic updates or signatures.
- Containing an extension. The properties kept are the ones about **agents** (§8). **Native extension code in the engine
  can read the vault key and every value: (a) and C4 are not boundaries against the extension itself (K4).**

Acceptance tests (placeholders until QA assigns IDs):
- `EXT-SWAP-1` (M2): with a fake provider crate X enabled, switch the project to crate Y. Y is usable; X's agent is kept
  and refuses with `409 provider_unavailable` naming X; the board is unchanged; a built-in agent resumes its session.
  Switching back restores X, from the build cache.
- `EXT-SWAP-2` (M3): the same through the API and CLI on hosted. Exactly one restart of that project, no other project
  restarted.

## 2. Today

| Where | What is there |
|---|---|
| `wheel-core/src/registry.rs` | `Extensions`: agents, programs, codecs, listeners, dialers. Compile-time registration. On main the first registration of a name silently wins |
| task 30 M0 (branches) | Duplicate names are an error naming both registrants; each claim records its registrant; `install(name, register)`, `freeze()`; `wheel_engine::EngineBuilder::default().extension(name, register).run()` |
| `wheel-board/src/node.rs` | `enum Harness { Claude, Codex }` |
| `wheel-board/src/extension.rs` | The `extension` node type: inert, no kind registered |
| `wheel-std-extensions/src/harness/` | `DriverRegistry`, a second registry keyed by that enum; `enum AcpAdapter` |
| `wheel-kernel/src/auth.rs` | Credential names, token kinds, login stores and config-dir env are `match harness` |
| `wheel-engine` call sites | **None asks the registry to run anything.** Agents go through `DriverRegistry`, scripts through a fixed language match, ingress and tools use their own code. The registry is only listed by `/v1/primitives` |

The last row is the largest fact in this plan: **a crate can register something today and nothing will use it.** §3.4 lists
what each seam needs.

## 3. The extension format

### 3.1 A crate

- A git repository whose root is one Cargo package with a library target, addressed by `https` URL and a full 40-hex commit.
  No tags, branches or short hashes. It **commits its `Cargo.lock`**; a crate without one is refused (`no_lockfile`).
- **Id** = the package name, `^[a-z][a-z0-9-]{0,62}$`. Refused: `wheel-core`, `wheel-engine`, `wheeld`, `resolve`,
  `claude`, `codex` and every built-in node type name. Two sources with one id cannot both be installed.
- It depends on `wheel-core` by semver: `wheel-core = { git = "https://github.com/Morgandri1/wheel", version = "0.1" }`. At
  build time Wheel patches that source with its own `wheel-core`. Install and build require the resolved graph to hold
  **exactly one** `wheel-core`, the patched one; otherwise they fail with `wheel_core_mismatch`, naming the required and the
  actual version. (An unused patch is only a Cargo warning, so this is checked, not assumed.)
- A change to a registry trait or signature therefore bumps `wheel-core`'s minor version while it is 0.x. This is a release
  rule Wheel has to keep.
- One entry point at the crate root:

```rust
pub fn register(ext: &mut wheel_core::Extensions) -> Result<(), wheel_core::RegistryError>
```

  This is task 30's `Registration` type, already implemented and tested. **It differs from the ruling's wording**
  (`&mut ExtensionsBuilder`): `ExtensionsBuilder`'s methods take `self` by value, so a `&mut` builder could not call them,
  and its errors are only reported at `freeze`. sdk to confirm.
- Dropped from revision 1: manifest, archives, digest lists, artifacts per platform, `node | binary | wasm` runtimes, and
  "no native code in the engine". A crate may embed a WASM interpreter or spawn a process as it likes (Appendix A).

### 3.2 What a crate may register

| Kind | Trait | Name clash |
|---|---|---|
| agent | `wheel_core::agent::Agent` | build fails, naming both |
| program | `wheel_core::Program` | same |
| codec | `PacketCodec` | same |
| listener, dialer | `SocketListener`, `SocketDialer` | same |
| provider (new, M1b) | §4 | same |
| node type (new, M1c) | `NodeTypeHandler` (§12) | same |

Built-ins register first, so a crate cannot take their names. **Fixed, not a seam:** the `agent-prompt` envelope and its
escaping.

### 3.3 Static link (decided)

Extensions are statically linked by a host-side rebuild and take effect at a restart. Dynamic loading was **considered and
rejected**:

| | Static link (decided) | Rejected: `cdylib` + `abi_stable` |
|---|---|---|
| ABI | None needed: one compiler, one build | Rust has no stable ABI; every trait, `Arc<dyn>`, future and tokio type at the boundary needs a stable wrapper: a registry redesign |
| Author's code | Ordinary Rust against `wheel-core` | Against the wrapper types |
| Cost | A toolchain and build time on the host; one binary per set | No build on the host if artifacts are shipped, but then per platform and per Wheel version |
| Swap | One engine restart | One engine restart: loading happens at start anyway (Q1) |
| Failure | A named build error; the old binary keeps running | A crash or memory unsafety at load |

`dlopen` buys nothing once a restart is accepted.

### 3.4 Seams the engine must grow before a registration does anything

| Seam | What is missing | Milestone |
|---|---|---|
| program (Script languages, first per Q13) | The script runner must ask the registry. `ProgramInput` carries **no source**, and a registered `Program` is one instance per engine, while source is per node. There is no handle for calling the board under the node's wires | M1a |
| agent | The supervisor takes `HarnessDriver`s (`wheel-std-extensions`), not `Agent`s. `Agent::open(resume)` gets **no per-agent context**, and `AgentSession` has no rate-limit, startup-failure or resume-rejected signal. So an agent crate cannot yet run as a supervised agent: §3.4's session contract adds both | M1b |
| provider | The registry kind itself, and drivers built from it | M1b |
| codec | Call sites at the edges | M4 |
| dialer, listener | Call sites; for listeners, the `extension` node as the only place input can enter | M5 |

**The engine handle: `NodeHost` (ruled; shape confirmed by sdk-core, a proposal with no code yet).** `wheel-core` defines
the traits and stays std-only: no `Command`, `NodeUid` or `wheel-board` type appears in a signature. The engine implements
them over `wheel-kernel`, bound to the node's uid.

```rust
trait NodeHost {
    fn spawn(&self, spawn: Spawn) -> io::Result<Box<dyn NodeProcess>>;   // Spawn { program, args, env }
    // read, tail, find, list, write, mkdir, remove_tree: each returns a BoxFuture
}
trait NodeProcess: Send {
    fn take_stdin(&mut self) -> Option<OwnedFd>;                          // and take_stdout, take_stderr
    fn wait(&mut self) -> BoxFuture<'_, io::Result<Option<i32>>>;         // cancel-safe
    fn terminate(&mut self, grace: Duration) -> BoxFuture<'_, ()>;
}                                                                         // Drop kills the group
```

- **spawn**: cleared environment, the node's uid and working directory. The engine applies the context's credential
  environment and `WHEEL_*` itself, the request's `env` cannot override a reserved name, and a second live process in one
  session is refused. A driver never sees a uid or a pid.
- **pipes** are `OwnedFd`, so a driver (or the ACP SDK) wraps them in its own async types. They are **real pipes**, in test
  doubles too: `tokio::net::unix::pipe::{Sender, Receiver}::from_owned_fd` refuses anything else.
- **signals and `Drop`** reach the whole group: `Child::kill` and `kill_on_drop` fail under the uid split.
- **files** are those of the node's config directory, which is closed to the engine. What they return is written by the
  node, so it is **untrusted** (AN2); the trait docs say so.

Agent sessions and `Program` runs both get it, and **an extension must use it** to start processes. Spawning its own way
would run the child as the engine uid with the engine's environment (`wheel.db`, the vault key), which undoes 070 and K6.
Trusted code can bypass the handle; nothing but this requirement stops it.

**Programs (ruled).** `ProgramInput` gains `source: Option<String>` only. The board handle, which enforces the script node's
wires, and the `NodeHost` above are a **separate context argument** to `Program::run`: `ProgramInput` derives `Serialize`,
`Deserialize` and `PartialEq`, so it cannot carry them. Task 30's data-only `LanguageCommand` registration stays the simple
path for "run this CLI". So agents, in-process programs and the node-type methods that may spawn (§12.3) have **one spawn path**.

**Vault values and in-process programs (S1, adversary; applies the inject-only ruling of §12.2).** A `Program` registered by a
crate runs in the engine, so it is extension code. **This is decided at each run, on the runner the language resolves to
then**, not on the node's config, so a crate update or a newly enabled extension that turns a language into an in-process
`Program` still gets no vault env; refusing the language change (below) is only the second line. For its Script nodes the engine puts **no vault-derived value** in
`ProgramInput.env`: a script→vault `read` wire gives it nothing, however the wire was made (by hand, `grant` or `place`).
Secrets reach it only over an `inject` wire on the script node, under the extension-node rules: Session consent (§7.4), the
selected keys only, output redaction (T5), and no vault wire on an owned node (T3). Changing a Script node's language to such a program
is refused while the node holds a vault wire, so an existing wire is never turned into consent. A data-only
`LanguageCommand` child is its own process under the node's uid and keeps built-in script rules. Any exception is for PM or
Morgan to rule. Test: a script→vault `read` wire made by `grant` or `place` (or by hand) gives an in-process program no vault env; with an `inject` wire it
sees exactly the selected keys; the language change is refused.

**Agents and providers: the session contract (ruled by sdk on sdk-harness's review; `wheel-core` shape confirmed by
sdk-core, no code yet).** `wheel-core` owns one contract, and it is opened on the plan's `Provider` (§4.2).
`Agent::open(resume)` is unchanged.

```rust
trait Provider {
    fn spec(&self) -> &ProviderSpec;
    fn open(&self, ctx: SessionContext) -> BoxFuture<'_, Result<Box<dyn AgentSession>, AgentError>>;
}
```

The engine adapts the session to `HarnessDriver`. Built-ins stay native `HarnessDriver`s, with no behaviour change. A crate
depends on `wheel-core` only, never on `wheel-kernel` or `wheel-std-extensions`. `AgentEvent` becomes `#[non_exhaustive]`,
which bumps `wheel-core`'s minor version (§3.1).

`SessionContext` is `#[non_exhaustive]`:

- `node_id`, `node_name`, `run_id`; `resume: Option<String>`; `model: Option<String>`;
- `system_prompt` (preamble and ctx) and `system_prompt_file`;
- `mcp_servers: Vec<McpServer { name, command, args, env }>`, typed data: claude's `mcp.json` is written by the claude driver;
- `cwd`, `config_dir`, `tmp_dir`;
- `env: SecretEnv`, the credential environment;
- `host: Arc<dyn NodeHost>`.

The engine applies C4 (`read` and `inject` modes) and reserved-name filtering **before** it builds the context; the crate
never filters. `SecretEnv` and `McpServer` redact in `Debug`, and nothing here is `Serialize`. Nothing passes through
process-wide state.

**Events.** `Started`, `Delta`, `ToolCall` and `Unknown` stay. Added or changed:

- `RateLimited { status, window, utilization, resets_at }`;
- `ForeignSession { session_id, raw }`, which F008 needs apart from `Unknown`;
- `Log { line }` (stderr; the engine redacts it);
- `Complete { .., failure: Option<Failure> }` and `Closed { exit_code, failure: Option<Failure>, reason }`.

`Failure` is `#[non_exhaustive]`: `NotLoggedIn`, `RateLimited`, `ResumeRejected`, `Misconfigured(String)`,
`Other(String)`. It is one enum
on both events, because authentication can fail at start or during a turn. Classification stays inside the driver, so
`classify_startup_failure` leaves the engine-facing contract.

- **`Misconfigured`** is only for a configuration error the driver positively recognises, whatever session is resumed. The
  engine keeps the session on it, so a driver that used it as a catch-all would retry a dead session id for ever.
- **`Other`** is every failure the driver does not recognise, a crash included.
- **`RateLimited`** is for a quota or rate limit the driver recognises as the reason it cannot go on.
- **`ResumeRejected`** is for a driver that can tell the session is gone. Drivers usually cannot, so it is an explicit extra,
  not the only trigger for starting fresh. A driver must never silently start a fresh session.

**Opening and failing.**

- `open()` returns once the process is spawned, and errs only if it could not be. Handshake failures arrive as `Closed`.
- **The engine rule** for `Closed` before `Started` with `ctx.resume` set. It decides whether the stored session survives:

  | What closed it | Stored session |
  |---|---|
  | the engine itself (stop, shutdown, park, interrupt), whatever the driver reports | kept |
  | `failure: None` that the engine did not ask for | kept the first time, **cleared on the second consecutive one** |
  | `NotLoggedIn` | kept: a login fixes it |
  | `RateLimited`, or `Other` whose text the engine's quota fallback recognises | kept: waiting fixes it |
  | `Misconfigured` | kept: a config change fixes it |
  | `ResumeRejected` | cleared at once: the driver knows it is gone |
  | `Other`, unrecognised | kept the first time, **cleared on the second consecutive one** for the same session id |

  A harness that died without saying why is as unexplained as an unrecognised failure, so the two share one count. The
  first leaves the session for one more start, which covers a passing network or disk error; the second stops a corrupt
  session from looping. The count is stored with the session id, so it survives an engine restart. It returns to zero on
  `Started` and goes when the session does. The kept rows neither add to it nor reset it. A close during engine shutdown
  counts as the engine's own, since the signal can reach a child before the engine asks it to close.

  This changes today's behaviour, where any exit before init with a stored session clears it.

  Tests (QA assigns IDs):
  - a stop and a shutdown during startup keep the session, however often; two unasked `failure: None` closes clear it;
  - `NotLoggedIn` and a rate limit, twice each, keep it;
  - one unrecognised failure keeps it, and a `Started` between two of them resets the count;
  - a corrupt session is cleared after exactly two failed starts, across an engine restart, and the third start is fresh.
- **Start backoff.** After any failure before `Started` (with or without `ctx.resume`, whether the session was kept,
  counted or cleared, and including an `open()` that errs), the node's next automatic start waits: 5 s, doubling to 10
  min, reset on `Started`. `RateLimited` keeps its own window when it has one. Queued messages stay queued and start the
  node when the wait expires; a new message does not shorten it. An operator's start is not automatic and does not wait.
  A close the engine asked for is not a failure. This is the only retry timer.
  **Owner:** the supervisor's start path (sdk-runtime, at implementation time).
  - Test: 10 messages queued after a failure before `Started` cause at most one spawn before the first wait expires.
- Before `Started`, the agent shows why it is waiting: `NotLoggedIn` needs auth; `RateLimited` is rate limited;
  `Misconfigured`, `Other` and `ResumeRejected` are errors with their text; an unasked `failure: None` is an error saying
  the harness exited without giving a reason. A close the engine asked for is a plain stop. After `Started`, `Closed`'s
  failure does not affect status.
- `Complete { failure: Some(NotLoggedIn) }` replaces the supervisor's `classify_startup_failure` call on turn text. The
  engine **keeps** its quota text fallback, because `RateLimited` is optional.
- **Login:** v1 crate providers are key-only (vault). There is no login trait.

**Semantics**, written down in `wheel-core` in place of `DriverSession`:

- the driver encodes inside `send()`, and the supervisor's panic belt wraps that future;
- `interrupt()` may end the session; the engine then reopens with `resume`;
- `close()` is TERM, grace, KILL on the whole group, which removes `pgid()` from this contract. The supervisor stops using
  `pgid()` (sdk-runtime). Built-ins stay native `HarnessDriver`s, so this changes nothing for them;
- the **driver** matches session ids (F008) and emits `ForeignSession` for a mismatch. `Delta` and `RateLimited` carry no
  id, so the engine cannot check them. The engine does not rely on the driver alone: wherever an event carries a session id
  (today `Started`, and any event that gains one), it checks it again;
- `next()` is cancel-safe;
- **usage** (cost, turns) is cumulative **for this child process, from zero**. A provider whose own total survives a resume
  (Claude does after a clean exit) subtracts the restored total, or the supervisor counts it twice. So that finding 071 does
  not become part of this contract (adversary G1):
  - the subtracted baseline **never comes from a node-writable file** (AN2): it comes from the harness's own top-level event
    for this child, or from the engine's record. The second needs a field in `SessionContext`, which is sdk-core's to add;
  - the engine treats a child's totals as **monotonic**: it ignores a decrease and logs it, and the agent's and project's
    spend totals only grow. Test: a driver reporting a total lower than its previous report leaves budget spend unchanged;
- `ToolCall` and `Delta` are for display: the engine never executes a tool from them;
- an `AgentTurn`'s content is the envelope the engine built, with role user.

Both F008 conformance assertions move to `wheel-core`'s `testing` feature, so a crate provider can run them.

## 4. Provider identity, registry, schema, credential names (sdk-core)

**Status: sdk-core's draft, edited for the crate format; owner review pending.**

### 4.1 ProviderId replaces Harness
- `ProviderId`, a string newtype, `^[a-z][a-z0-9-]{0,62}$`, **defined in wheel-core and re-exported from wheel-board**
  (wheel-board depends on wheel-core, so the registry could not name a board type). Field stays `AgentConfig.harness`;
  "claude"/"codex" serialize as today, so no data migration.
- `harness` is required today (no serde default). A default of "claude" would be a change, so it is not made: the field
  stays required on the wire for older clients until a migration note says otherwise.
- **No match on the provider may have a catch-all that means claude or an API key.** Today `token_env` has `(Claude, _)`
  and `classify_token` has `_ => ApiKey`. A third provider holding an `sk-ant-oat` token must not classify as an API key,
  and the `api-key-only` gate refuses an unresolved provider.
- `ProviderId` is not `Copy`, unlike `Harness`: expect wide mechanical churn, mostly in kernel `auth.rs`.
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
- `Provider` is `spec()` and `open(SessionContext)` (§3.4). wheel-core holds the trait, its data and the session
  contract. A built-in's driver and auth behaviour live in the harness crates; a crate implements the session contract and
  the engine adapts it.
  Built-ins register claude and
  codex first.
- The registry is frozen at boot, so enable and disable take effect with the next engine start.
- Depends on task 30 M0 (not on main yet).

### 4.3 Provider data (wheel-board and wheel-core)

A provider is registered in code: `register_provider(id, Arc<dyn Provider>)`. It declares:

- `id`, `label`;
- `agents: [{ id, protocol }]` and `default_agent`. Agent ids are unique within their provider only, so the registry of
  agents lives in the provider's descriptor, not in the global `agent` map with its default fallback. v1 runs
  `default_agent`;
- `credential_keys: [{ env, kind }]`, `config_dir_env`, `engine_env`, `models`.

`config_dir_env` is the one variable the engine sets to the node's private config directory. It passes `valid_env_name`,
differs from every credential name and is not reserved (except `CLAUDE_CONFIG_DIR`, `CODEX_HOME`). Every `engine_env` name
passes `valid_env_name` and is not reserved (`PATH`, `HOME`, `IS_SANDBOX`, `NODE_OPTIONS`, `LD_*`, `WHEEL_*`); those names
are then reserved for that provider's agents only. There is no manifest: these are checked when the registry is frozen, and a
violation fails the build's self-check (§5.2).

### 4.4 Schema and back-compat
- node.json: `harness` goes from enum to patterned string (web types become `string`; the UI lists providers from engine
  info, extending EngineInfo.harnesses). No manifest type is exported.
- Board files and wheel.toml: existing files unchanged. apply's `validate_with_harnesses` takes the target engine's
  provider ids and keeps refusing unknown ones. A board file never names a URL or triggers an install, enable or build.

### 4.5 Credential names and task 31 checks
- One-name-one-source is keyed on the effective env name, so it needs no provider knowledge. Two providers may declare
  the same credential name.
- At registry freeze (and so in the build's self-check), refuse: a credential name or an engine_env name that fails
  valid_env_name or is reserved; an engine_env name equal to any
  provider's credential name (otherwise one crate could reserve ANTHROPIC_API_KEY and break claude). The Claude
  session conversion stays built-in and claude-only.
- **C4, task 15 policy (kept; approved by Morgan).** CLAUDE_OAUTH_SESSION and CLAUDE_CODE_OAUTH_TOKEN are also refused as
  credential names **from crate-origin registrants only**; the built-in claude provider declares both.
- A provider's engine_env and config_dir_env names are reserved **for that provider's agents only**, never
  project-wide. This is correctness, not containment: one crate must not stop another agent's vault key from
  working. The set passed to the kernel is per agent (the built-ins' plus its own provider's), and a stored key that
  becomes reserved is skipped at spawn and reported in skipped_env (reason reserved).
- The static `is_credential_key` and `reserved_env_name` become a names set (built-ins plus enabled providers) passed
  explicitly into the kernel functions, not a global. Fallback splitting uses the union, so a crate provider's key in a
  `fallback_vault` is still treated as a credential; a crate provider's agent takes nothing from a `fallback_vault` (§6.0).
  Auth detection uses the agent's own provider's names.

### 4.6 sdk-core's open questions, with recommendations
a. Unknown id: carry and refuse to run (above).
b. Hot enable without restart: no (ruled, Q1). Enable and disable take effect at an engine restart.
c. Where the enable record lives (sdk ruling): the host is authoritative. The installed set {id, url, commit,
   lock_sha256} is in the host's store (operator); per-project enablement is held by api (admin) and pushed to the host,
   which builds and picks the binary. There is no kernel enable table.
d. Provider base URLs: not from a vault (routing names are reserved) and not in v1; if needed later, a typed
   node field, or built into the crate.
e. Moving claude/codex token classification (kernel auth.rs matches on Harness) behind the trait: keep the built-in
   match keyed on id first, move in a second step.

## 5. Install, build and load

### 5.1 Install (operator only; runs no crate code)

1. Check the URL (`https` only; the SSRF policy of §3d applied to its host; **no credentials, ever**, and no token or
   userinfo in the URL) and the 40-hex commit.
2. Fetch exactly that commit as the fetch uid, with a cleared environment, its own `CARGO_HOME`, no git config from any
   user, no hooks and no submodules. Verify `HEAD` equals the commit.
3. **Refuse the crate's own checkout if it holds `.cargo/config`, `.cargo/config.toml`, `rust-toolchain` or `rust-toolchain.toml`**
   anywhere (`source_refused`), before any Cargo call (R1). Cargo reads config from its working directory and every
   ancestor, and that config can run programs (credential providers, `git-fetch-with-cli`) or replace sources. Run every
   Cargo command from a fresh per-install work directory outside the checkout, with `--manifest-path`, a root-owned
   `CARGO_HOME` config, and the toolchain's own binaries with `RUSTUP_TOOLCHAIN` pinned.
4. **Point `wheel-core` at Wheel's own copy first:** a `[patch]` to the engine's bundled source, so Wheel's repository is
   never fetched. A patch changes `wheel-core`'s lock entry, and `--locked` then refuses (checked with cargo 1.101), so the
   host adjusts a **copy** of the committed `Cargo.lock` offline. Every entry in the copy is either unchanged from the
   committed lock, byte for byte, or belongs to `wheel-core` plus **exactly its transitive dependency set in Wheel's
   `Cargo.lock`** and is taken from there; anything else refuses the install. Test: a lock that differs from the committed one
   in an entry outside that set is refused. A registry entry whose checksum differs from the committed lock refuses, and the newer value
   is never taken. Then `cargo fetch --locked` and `cargo vendor --locked --versioned-dirs` against the copy. The host never
   picks a version itself: otherwise the operator's commit would pin the crate but not the code that runs. A missing or
   stale committed lock is refused. Any failure stores nothing. The local check behind the cargo 1.101 note used one git
   dependency and **no registry dependencies**; QA's test plan needs a row for a crate that has them.
5. Vendored crates that ship such files are **not** refused: Cargo reads config only from its working directory's ancestors
   and `CARGO_HOME`, never from a dependency's directory, and the pinned `RUSTUP_TOOLCHAIN` overrides a toolchain file. So
   every `cargo`, `rustc` and `rustup` call runs outside the checkout and vendor trees with `--manifest-path`. Test: a
   vendored crate ships a `.cargo/config.toml` with a credential provider or alias, and none of it is honoured. Check the `wheel-core` rule (§3.1). Record the commit and the lock's sha256 in the audit row.

With that, `cargo fetch` and `cargo vendor` run no crate code. **Dependencies come from crates.io only, apart from
`wheel-core`** (R4): a git dependency would be a second source nobody reviewed, with no registry checksum, and is refused
(`source_refused`). The only operator-chosen network destination is then the crate's own URL. Cargo does its own
networking, so the engine's IP-pinning SSRF guard cannot cover it; that residual is accepted for an operator-only action.
The working-directory, `CARGO_HOME` and toolchain rules of step 3 apply to the build and the generated crate too.

### 5.2 Build (one per enabled set)

Generated crate, sorted by id:

```rust
fn main() -> std::process::ExitCode {
    wheel_engine::EngineBuilder::default()
        .extension("acme-greet", acme_greet::register)
        .run()
}
```

- **Lock reconciliation (sdk ruling, K1).** The build lock starts from Wheel's `Cargo.lock` merged with the committed lock
  of every crate in the set. Resolution must keep **every version present in any of them**; anything else is the named
  failure `lock_conflict`, listing the package and versions. The one exception is `wheel-core`, replaced by Wheel's own
  (§3.1). Sources are assembled from Wheel's vendor tree and those of this set's crates only, the lock is completed offline
  and checked entry by entry, then `cargo build --frozen --offline` with a root-owned Wheel source tree and toolchain.
  Every `build.rs` and proc macro in the graph runs at build time, which is why the whole graph is pinned. The audit row
  records each commit and the final lock's sha256.
- **What that costs.** One Cargo graph holds a single version of each semver-compatible package. A crate that locked
  `serde 1.0.2` cannot be built into a Wheel that locks `1.0.3`, and two crates that differ cannot share a project. So
  authors start from Wheel's lock (§2 of the guide), and **a Wheel update that moves a shared dependency leaves such crates
  stale** until their authors push a new commit (§5.3). O9.
- **Build key** = sha256(Wheel source commit, sorted (id, commit), set lockfile, rustc version, target). The last two are an
  addition to the ruling: without them a toolchain change silently reuses a binary. Binaries are cached by key; projects
  with the same set share one.
- **Build uid (K2):** never root, the engine, the daemon or an agent, and never inside a tenant sandbox. `env_clear` plus
  an allowlist; no read access to `host.db`, any secret or any project data directory. Its own `CARGO_HOME` and target
  directory outside every project tree; a project's agent-owned `.cargo` is never used. One build slot with memory caps.
  Network for the fetch step only.
- **No network during the build, enforced by the kernel** (R3), since `--offline` binds Cargo and not a `build.rs`. A
  seccomp allowlist on `socket()` and `socketpair()` permits `AF_UNIX` only, so `AF_INET`, `AF_INET6`, `AF_NETLINK`,
  `AF_PACKET` and the rest are denied, with the syscall architecture check (U2 of the uid split). It must also deny
  `io_uring_setup`, which can create sockets without those calls. It needs no capability.
  `AF_UNIX` still reaches abstract-namespace sockets, which have no file permissions, so the build uid also gets Landlock's
  abstract-socket scope where the kernel has it (ABI 6, Linux 6.12). Elsewhere this is a recorded residual (R3a).
- The fetch and build uids are **host** uids outside every project's uid block and group, with no capability.
- All processes of the build uid are killed when a build ends.
- **Self-check, run as the build uid:** the new binary runs `--check-extensions` (register, freeze, provider checks, exit).
  A duplicate name fails the build here, not at a project's start. Root never executes crate code.
- **Root installs the output:** after killing the build uid's processes, it copies the one regular file (`O_NOFOLLOW`) to
  `<store>/bin/<key>/wheel-engine`, root-owned 0755, and records its sha256, **checked before every exec** (K3). **Every rebuild** records `digest` (sha256 of the built engine) and
  `previous_digest` in `extension_audit`; builds are not assumed reproducible. That hash says the
  file has not changed **since install**; with no reproducible build it cannot say the build was honest.
- **No shared writable target directory (R2; replaces the earlier persistent one).** A warm base is built with no
  extensions, then made root-owned, and **copied** for each set's build. Otherwise one crate's `build.rs` could poison
  objects that go into another project's binary. Test: a `build.rs` that writes into a target directory path does not
  affect a later build of a different set.

### 5.3 Scheduling

- One host-wide build slot: one build at a time, nice'd.
- **Binary store cap:** 2 GiB per project (`extensions.store.per_project_bytes`). Least-recently-used binaries are
  evicted down to the cap, never the one in use, so eviction never leaves a project with nothing. A single binary larger
  than the cap refuses the build (`build_capped:store_bytes`) and the old binary stays. A binary shared by several projects
  counts against each and is removed only when none keeps it.
- **Build caps (K2)** are host config. Over any cap the build is killed, the old binary stays, and the audit records
  `build_capped:<which>`, one of `build_capped:timeout_secs`, `build_capped:memory_bytes`, `build_capped:disk_bytes` or
  `build_capped:store_bytes` (the store cap above). `jobs` limits the build and never kills it, so it has no value.

  | Key | Default |
  |---|---|
  | `extensions.build.timeout_secs` | 1800 |
  | `extensions.build.memory_bytes` | 8 GiB |
  | `extensions.build.jobs` | 4 |
  | `extensions.build.disk_bytes` (per build directory) | 20 GiB |
- Enable saves, the project shows `building` (skipped on a cache hit), then one drain-restart onto the new binary.
- **A failed build keeps the old binary** and shows `extension_build_failed` with the end of the compiler log, to the
  operator and project admins only.
- **Wheel self-update** rebuilds every active set before swapping. A set that fails stays on its previous binary, flagged
  `extension_engine_stale`.
- **Rollback floor:** a previous binary is an older engine. If its Wheel version is below the new release's floor (a data or
  host-contract migration it cannot handle), it is **not** run: the project is stopped with `extension_below_floor` until its set
  builds or the set is changed. Staying stale never crosses a floor.

### 5.4 Loading

There is no load step: the extensions are in the binary. `EngineBuilder` runs the registrations, `freeze()` closes the
registry, and components and drivers are built from that frozen registry. The host (or wheeld) picks the binary: the
project's `<store>/bin/<key>/wheel-engine`, or the stock one when the set is empty. It is root-owned, so the process
backend execs it directly; the docker backend mounts it read-only into an image with the same libc it was built in.

`GET /v1/primitives` gains the compiled extension ids and commits, and `providers`. That is the `running` truth.

A running turn is drained first (task 28 §2.3a). Queued messages stay queued; parked agents resume. An agent whose provider
is gone keeps its queue and session record and takes the `provider_unavailable` path.

**Self-update on wheeld.** The daemon runs as the user and cannot start a root build, so a self-update leaves each set on
its previous binary (floor permitting) until the operator rebuilds with `sudo`.

**wheeld (O3, ruled).** Today wheeld runs every project's engine inside its own process (`embedded.rs`), so it cannot give two
projects different sets. A project with a set runs its built engine as a child process; other projects stay embedded. This
replaces "rebuild wheeld" and leaves the self-updated daemon binary alone. **Cost, in M2:** embedded engines get the update
hook (`UpdateHook`) and shutdown in-process, so a child needs an IPC equivalent of both (reachable only by wheeld and that
engine: an inherited descriptor, or a socket no agent uid or gid can reach; no secret on argv), plus a health check, restart, and a
drain before a daemon update.

### 5.5 Runtime (sdk-runtime; rulings by sdk)

**Load order.** The generated `main` hands `EngineBuilder` the built-in `wheel-engine` registration first, then the
extensions sorted by id. The engine hardens the process, reads `Config`, runs every `register` and freezes; a duplicate
stops startup before anything is opened. Everything that depends on providers is then built **from that one frozen registry,
before the supervisor exists and before any autostart or queue drain**: the driver registry (`serve` uses `with_drivers`, not
`Supervisor::new`'s `default_registry()`), the per-provider credential and reserved name sets for the kernel,
`/v1/primitives` and engine info. `register` only registers: **no IO, threads or environment reads**, so
`--check-extensions` runs it with no `Config`.

**Resolving a provider at spawn.** `config.harness` -> exact lookup -> driver, with no default and no fallback, before any
token mint or credential materialisation. The engine cannot tell "disabled" from "not installed", so there is one code,
`provider_unavailable`, naming the id. No new status: the agent is `error` with `last_error`
`provider_unavailable: <id> ...`. Messages stay queued (neither consumed nor marked errored), the session record is kept and
there is no retry timer, a rate-limit resume timer included. API start, create and apply answer 409. Tests: a new message to
such an agent does not loop; a rate-limit resume timer ends the same way.

**What a sandbox sees.** Only the built engine, `<store>/bin/<key>/wheel-engine`, root-owned with root-owned ancestors;
docker mounts it read-only. Sources and vendor trees are never visible to it. The sha256 is checked before every exec by
whoever execs it; an engine checking its own hash proves nothing. **A provider's agent program is not covered by that
hash:** the operator installs it at a pinned version, the engine resolves it to an absolute path at start and, hosted,
refuses one whose file or any ancestor an agent uid can write. It resolves with the engine's own fixed `PATH`, never one the
node or an agent can influence, and "can write" counts the agent group, any shared-workspace group, world write and a
symlink in an ancestor, not only the owner. Test: a program in a shared-workspace-writable directory, and one reached
through a symlink in an agent-writable directory, are refused (`program_path_refused`). A missing program is a named start
error. On single-uid
wheeld this is the X3 residual.

**Sandbox profile**, the same as a built-in harness: cleared environment plus the platform allowlist, per-node 0700 config
directory, per-node token file, workspace cwd, own process group, one stdin writer, and the engine's uid restrictions and
rlimits. **The engine sets the process group and owns the kill** (`as_node::KillGuard::group` as the node's uid under the
split), not each driver and not `kill_on_drop`. A built-in driver only adds to the `Command`; a crate's session spawns
through the engine handle, which does both. This is a convention for trusted code, not containment. K6 stands. A child that
calls `setsid` or forks twice leaves the group, so under the split **stop and park also kill every process of the node's
uid** (`as_node::signal_all`). Test: a `setsid`'d grandchild survives neither.

**Sessions, restarts and upgrades.** An upgrade is a restart: the running turn drains, children stop, and parked and queued
agents continue on the new binary at their next message; ephemeral agents start fresh. With the same provider id at a new
commit the engine tries the resume, and a resumed session that never initialises is cleared, with an event.

- `provider_id` is stored beside `session_id` (an `agent_state` column; sdk-core). A session is **never** resumed under a
  different provider: it is cleared, with an event.
- Changing a running agent's provider parks it after the turn.
- A non-built-in provider gets a config directory per (node, provider), so it never reads another's session or login files.
  Built-ins keep their paths.
- No background credential refresh for extension providers in v1.

## 6. Harness: built-in and extension providers (sdk-harness)

**Status: draft, owner review pending.**

### 6.0 What an extension provider is (editor's reconciliation)

An extension provider is **compiled code** that implements the session contract of §3.4; `ProviderSpec` is the data its
registration supplies. In v1 a crate provider has:

- **vault-only auth**: its credential keys come from a wired vault. There is **no login trait** in v1: no login flow, stored token, CLI login or auth probe
  hook, so it reports "authenticated" only as "an accepted key is wired";
- **no `fallback_vault`**;
- none of §6.1's hooks. Those are for built-ins; hooks for login flows may come later.

C4 (§8.3) applies, and `ApiKeyOnly` refuses crate-origin providers before any token-shape check. The operator's
`adapters.toml` of `docs/proposals/configurable-adapters.md` (`sdk-harness/adapters-proposal` @ 659b944) is a separate,
data-only feature and not part of this plan. Where §6 says "file-declared" or "file provider", it refers to that other
feature. Nothing is ever loaded from board, vault or tenant data. §6.3's invariants are what a crate is **expected** to
keep; being linked into the engine, it is not held to them by force.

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
that are Rust, for built-ins in v1: login flows, credential materialisation, cost baseline, auth probe,
limit parsing. A file-declared provider gets no hooks. Do not turn the cost baseline or the OAuth flows into manifest
options.

Auth probe: do not promise a uniform one. The contract names `claude auth status --json` and `codex login status`, but
GET auth is decided from stored files and vault keys; I found no code running those probes (grep of
agent_routes/auth.rs, not exhaustive). RECOMMEND an optional hook; file providers report "authenticated" only as "an
accepted key is wired".

Acceptance for zero change: stored boards byte-identical ("claude"/"codex" keep their spelling); per built-in and per
build, a snapshot test of program, args, env names and new/load request params, taken **after 070 lands** (it changes the
spawn: `run_as`, `TMPDIR`, prompt and MCP content) and before the refactor. A baseline from before 070 compares against
dead code.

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

A provider is trusted code; the agent it runs is not. So these are to hold for every provider. Items 1-4 and 6, and env_clear
in 5, exist today; the reserved env names (5) are a requirement the plan must add. No provider declaration turns off:
1. One process per agent, one stdin writer (supervisor), one delivery per turn.
2. Envelope framing and escaping: built by the engine before the driver sees it. For compiled drivers, keep the one-line
   stdin conformance tests (a4313f1d) and require them of any new driver.
   An out-of-tree crate cannot run tests inside `harness/driver.rs`, so `wheel-core` **exports a conformance kit** (one-line
   framing, F008 session match, turn completion) that items 2 to 4 are checked with.
3. Event integrity (F008): events only from the child's protocol stdout, matched to the current run and session id;
   content is never parsed as an event. Built-in drivers run both assertions in harness/driver.rs; a crate runs the kit.
4. Turn completion only from the protocol response, with the engine's own timeout and kill. A provider's "done" is not
   otherwise trusted.
5. env_clear spawn, per-node config dir and, once 070 lands, per-node uids (§8.2, K6); secrets never in argv or logs;
   reserved env names refused (PATH, HOME, IS_SANDBOX, NODE_OPTIONS, LD_*, WHEEL_*).

> Editor's note: per-node uids do not exist before 070. Built-ins do not rely on them until then, and no crate provider
> starts until they do (K6).

6. Wire checks on every CLI/MCP call: the capability is the node token, never anything the provider states.
7. Credential rules: values arrive only over the node's own wires, under task 31's read/inject modes. **C4, task 15 policy (kept; approved by Morgan).**
   Claude subscription credentials (CLAUDE_OAUTH_SESSION, CLAUDE_CODE_OAUTH_TOKEN) are never exported to or readable by
   a non-built-in provider; a crate provider cannot claim those key names; ApiKeyOnly refuses non-built-ins before any
   token-shape check.
8. Self-reports are taken as reported: cost, usage, limits, model lists. CONSEQUENCE to state in the plan: max_usd cannot be
   enforced for a provider that reports no cost (codex today) or lies. max_turns is engine-counted and is the only hard
   budget. Bound and escape all reported strings, which carry agent output.

Also: a provider program runs with the agent's credentials and full tool access. Choosing it is a trust decision by the
host operator.

### 6.4 Lightweight/full split and the ACP SDK

- Keep the cargo features. harness-claude: no extra dependency. harness-acp: the official agent-client-protocol SDK
  5.10, default-features=false (we spawn the child; its process/stdio transports are unused). No bespoke JSON-RPC.
- The registry type and ProviderSpec must not require harness-acp or wheel-kernel: kernel receives
  a plain CredentialFacts struct from callers (kernel sits below std-extensions).
- A build without harness-acp must refuse an ACP provider entry with a named reason, not ignore it. Advertise from the
  registry (GET /v1/engine) so API/web never offer what the build lacks.
- No runtime npm/npx. Built-ins stay pinned in docker/Dockerfile.host; third-party adapters are installed by the
  operator at exact versions.
- RECOMMEND CI clippy + tests for both feature sets; the override of stream-json claude by ACP claude should become
  explicit (provider + transport chosen by the build) rather than HashMap insert order.

sdk-harness's recommendations: (1) `ProviderId` newtype; tolerate unregistered ids on load, refuse on write and start.
(2) A file entry may not override a built-in id. (3) No dynamic loading (§3.3). (4) Custom providers: vault-only
auth, no `fallback_vault`, in v1 (ruled for crate providers, §6.0). (5) Store the provider id beside `session_id` and compare before every stdin write
(sdk-runtime, sdk-core). (6) Order: snapshot tests; registry and id type with the built-ins; capability enforcement;
operator file; options to API and web.

## 7. Operator and admin surface

### 7.1 Who can do what

| Action | Who |
|---|---|
| install, remove | **Deployment operator only** (hosted: interactive Session, E1; wheeld: `sudo`) |
| list installed, show one | Operator; a project admin sees the installed list |
| enable, disable | Project **admin** tier, among installed crates, and on hosted an interactive Session (they start builds: E1, K5); wheeld: `sudo` |
| anything | **Never** agents, scripts or node tokens: no route, CLI verb, MCP tool or board or apply field triggers, steers or selects a fetch or build (K5) |

### 7.2 Store

`<store>/sources/<id>/<commit>/` (checkout with its lock), `<store>/vendor/<id>/<commit>/`, `<store>/bin/<key>/`.
All root-owned, written by root from the fetch and build uids' output (§5), readable by project uids only under `bin/`. It
lives outside the directory holding `host.db` and host secrets (C8); on a one-volume platform it is a subdirectory, and a
test proves traversal grants nothing else.

### 7.3 CLI

```
wheel extension ls [--project <id>]
wheel extension show <id>[@<commit>]        url, commit, lock hash, wheel-core requirement, dependency list
wheel extension install <git url> --rev <commit>
wheel extension enable  <id>@<commit> --project <id>
wheel extension disable <id> --project <id>
wheel extension rm <id>@<commit>            refused while any project enables it
```

- `--rev` is required. The operator's choice of commit is the trust decision.
- **K4 is said on three surfaces**, one text check each: `docs/EXTENSIONS.md`, the confirmation text of `install`, and the
  web enable dialog. Each says that an extension can read everything the engine can, the vault included.
- **K5 test list.** None of these triggers, steers or selects a fetch or build: a node token on any `/v1/admin/extensions*`
  or `/v1/projects/:id/extensions*` route; the CLI with only `WHEEL_TOKEN_FILE` (exit 3); MCP tools; board apply, import
  and templates; `place` and `grant`; the engine proxy to `/host/v1/extensions*`.
- Operator commands never use the node token: `--api-url` / `WHEEL_API_URL` and `--token-file` / `WHEEL_API_TOKEN_FILE`;
  `install`, `rm`, `enable` and `disable` on hosted use the Session from `wheel login` (E1, K5). With `WHEEL_TOKEN_FILE` set and no operator token the
  command refuses with exit 3 before any request.
- **Hosted enable and disable start builds, so they take an interactive Session too (K5, E1).**
- **wheeld:** `sudo /usr/local/libexec/wheel/wheeld extension install <url> --rev <sha>`, and `remove`, `enable`,
  `disable`. The API and CLI routes answer `409 extensions_managed_by_root` naming the command.

### 7.4 API and host (api's text, adapted; reviewed by api)

| Route | Does |
|---|---|
| `POST /v1/admin/extensions {url, rev}` | install |
| `DELETE /v1/admin/extensions/{id}@{commit}` | remove; `409 extension_in_use` while any project enables it |
| `GET /v1/admin/extensions` | list (operator; project admins see the installed list) |
| `PUT /v1/projects/:id/extensions/{id} {commit}` | enable |
| `DELETE /v1/projects/:id/extensions/{id}` | disable |

- Both per-project routes run under F4's push protocol on layer `extensions:<project>`. `{id}` and `resolve` are reserved
  like `wheel_core::flags::RESERVED` wherever they would sit beside static segments.
- `rev` is exactly 40 lowercase hex. Anything else (a branch, tag or short hash) is `400 invalid_rev`; `rev_not_found`
  means well-formed but absent after the fetch.
- A URL with userinfo or a query secret, or one that fails the §3d SSRF policy, is `400 url_refused`. `source_refused` stays
  the refusal of crate content after the fetch.
- Install is idempotent on `(canonical url, rev)`, since the id is known only after the clone: a second install of the pair
  returns the existing row with 200.
- On `wheeld` these routes answer `409 extensions_managed_by_root` (§7.3).

**E1, bounded age (adversary; M3).** The Session that hosted install, remove, enable and disable accept (they fetch or
build) must have authenticated within the last hour: if `auth_time` is older than 1 h the user logs in again, so a Session
pasted into a vault ages out. A token refresh does not move `auth_time`. A stale Session, one older than 1 h, gets
**`401 {code: "reauth_required"}`**. A Session that has no `auth_time` at all (`external` mode, or a `jwks` token without the
claim) gets **`403 {code: "auth_time_unavailable"}`**: logging in again cannot fix it, and the docs tell the operator to use
`local` auth or an identity provider that emits `auth_time`. The role check comes first, so only a caller who would otherwise be
allowed sees that code: a non-operator on install or remove, or a non-admin on enable or disable, still gets 404 (no
enumeration). Test matrix, on all four routes: non-operator (or non-admin) 404; ApiToken 404; stale Session of an operator
(or project admin) `401 reauth_required`; their Session with no `auth_time` `403 auth_time_unavailable`; fresh Session 2xx.

**Where `auth_time` comes from, per auth mode** (api; to go into `API.md`):

| Mode | `auth_time` |
|---|---|
| `local` | `sessions.created_at`, the login, read server-side and never from the JWT. A refresh does not change it; a new login makes a new row |
| `jwks` | The standard OIDC `auth_time` claim, required. A token without it is refused (`auth_time_unavailable`), so **these routes need an identity provider configured to emit `auth_time`, or they stay closed** (Clerk's session JWTs carry `iat`, not `auth_time`, by default) |
| `external` | No login time exists: `403 auth_time_unavailable` |

**E1, no ApiToken (api, adversary).** On hosted, `POST /v1/admin/extensions` and `DELETE /v1/admin/extensions/{id}@{commit}` accept only an interactive operator
Session. An operator ApiToken or WsTicket gets 404, the same answer as a non-operator: operator tokens end up in board vaults
(wheel-on-wheel, bootstrap scripts), and these routes install code that runs in every tenant's engine. Per-project enable
and disable are Session-only too: each starts a host build and a restart and adds native code to the project's engine. A
scoped token kind for automation (`extensions:admin`) may come later; it is never the default, never minted implicitly,
and shown once. Test: an operator ApiToken gets 404 on `POST` and `DELETE /v1/admin/extensions` and the same operator's
Session reaches them; a project ApiToken gets 404 on enable and disable.

**E1 also covers the consent wires (adversary).** Wherever §12 says a user consents, "a user, through the UI or API" means an
**interactive Session**, never an ApiToken (`wht_`) or a node token, with the same one hour `auth_time` bound:

- creating the `inject` wire to a vault of an extension node, or of a Script node an in-process extension program runs
  (§3.4, S1), through the wire routes;
- **widening an inject wire's keys** on such a wire;
- creating an extension-to-agent `write` wire through the wire routes.

Board apply never creates an extension's vault or agent `write` wire, whatever the credential and whether `allow_wire` is set: it accepts ApiTokens, so
`allow_wire` is not a user's consent (§12.2).

Whoever fronts the engine (api on hosted, `wheeld`'s own front on `wheeld`) owns the policy and the clock; the engine knows
the cell. The front strips the client's whole `x-wheel-*` namespace and stamps `x-wheel-actor-credential`
(`session | api_token | external | ws_ticket`) and `x-wheel-actor-may-consent`, whose value is:

- `1`, **only** for an interactive Session with `auth_time` at most 1 h old, or for a caller that passes
  `is_token_only_principal`;
- `unavailable`, for a `jwks` Session without `auth_time` and for `external` auth mode, where logging in again cannot help.

The engine never compares times or principals. On a consent wire it answers:

| Headers | Answer |
|---|---|
| `may-consent: 1` | allowed |
| `may-consent: unavailable` | `403 {code: "auth_time_unavailable"}` |
| no `may-consent`, credential `session` | `401 {code: "reauth_required"}`; web signs the user in again and reopens the dialog |
| anything else | 403 |

Any other `may-consent` value is treated as absent.

Test: each row on each of the three, with its own test: creating the inject wire, widening its keys, and the agent `write`
wire; a client-sent `may-consent` is stripped, and a value other than `1` or `unavailable` acts as absent. A node token
stays refused.

**Where the headers count (adversary F1).** The engine believes `x-wheel-actor-*` **only on a request authenticated with the
engine secret** (the path from the host and the API). On node-token requests (`/v1/cli`, `cli.sock`, MCP) and on ingress it
ignores the whole `x-wheel-*` namespace. The host relays `x-wheel-*` only from the API's bearer-authenticated calls and
strips it from public `/p/` ingress. Test: an agent's CLI request creating a consent wire, carrying
`x-wheel-actor-credential: session` and `x-wheel-actor-may-consent: 1`, is refused.

**Board apply, both sides (adversary F2).** The API never stamps `may-consent` on the apply route, **and** the engine's apply
path ignores it even when present. Engine test: an apply sent with the engine secret and `may-consent: 1` that carries a
consent wire is refused whole.

**wheeld.** The Session-only rule for the consent wires has one exemption, and it keys on **the caller**, never on the
deployment type: the token-only owner, as api's `is_token_only_principal` decides it (the `!token-only` account `wheeld`
creates, proved by a credential this deployment issued). wheeld's one local owner holds only a token, so that token creates
them (board apply still never does). Any other ApiToken is refused, on `wheeld` too. Tests: on hosted, an operator's
ApiToken with a matching `consent` object is refused; on `wheeld`, a token of any account but the token-only owner is
refused. The exemption reaches the engine as `may-consent`, stamped by `wheeld`'s front. Residual: on wheeld, an owner
token placed in a vault can create these wires, and on a single-uid `wheeld` (`shared_uid`) an agent can read the engine
secret and stamp `may-consent: 1` itself, so **F1 does not protect `wheeld`** (the same uid can already write the database).

Unchanged from api's design: the `Operator` and `ProjectAdmin` extractors with 404 on refusal; E1; the dedicated
per-project route under F4's push protocol (`extensions:<project>` layer, generation counter, echo, restore/`resolve`); the
host restarts, the API never calls `/restart`; one `extension_audit` table written in the same transaction as the change; no
catalog mirror; the engine proxy never reaches `/host/v1/extensions*`; flag `installed_extensions`; cap of 16 per project.

Changed by the new format:

| Was | Is |
|---|---|
| `POST /v1/admin/extensions {url, sha256}` (manifest) | `{url, rev}`; the host clones and vendors from the committed lock. Idempotent on `(canonical url, rev)` |
| `manifest_sha256`, `digest_list_sha256` | `commit`, `lock_sha256` |
| `PUT /v1/projects/:id/extensions/{id} {manifest_sha256}` | `{commit}` |
| `restart`: `none \| pending \| done \| failed` | adds `building` and `build_failed`, with the build key |
| Artifact size and archive checks | Caps on checkout and vendor size (256 MiB and 50,000 files), fetch timeout 180 s |
| Errors `hash_mismatch`, `bad_archive`, `bad_manifest`, `no_artifact_for_platform` | `invalid_rev`, `url_refused`, `extension_in_use`, `extensions_managed_by_root`, `rev_not_found`, `not_a_crate`, `no_lockfile`, `wheel_core_mismatch`, `lock_conflict`, `source_refused` |
| `WHEEL_EXTENSIONS` in the spawn env | The host picks the binary for the set; no extension env is passed |
| Audit actions | adds `build`, with the key and outcome |

Fetch refusals are audited. Logs carry URLs without query strings or userinfo; a URL with credentials in it is refused
(private sources are not supported in v1).

## 8. Security (for adversary)

**Trust, plainly: enabling a crate trusts it like the engine.** Its code runs inside that project's engine with the engine's
privileges, including the project's vault key, database and every agent's traffic. No capability check inside Wheel
constrains it. **An extension runs inside the engine process and can read the vault key and every vault value. C4 and (a) hold against
agents that run on an extension's provider, not against the extension itself (K4).** `build.rs` and proc macros additionally run at build time as the build uid; that uid protects **host**
secrets from a build, not the project from the crate.

The two properties kept are about agents:
- **(a)** an agent reads secrets only through its own node's wires;
- **(b)** an agent cannot modify what gets run: store, sources, vendor tree, cache or binary.

### 8.1 (b)

- The store and every ancestor are root-owned and not writable by the engine, daemon or any agent uid; the weakest item
  decides (C1). Checked before every build and every spawn of a store binary, with the binary's recorded sha256.
- No agent-writable path anywhere in a build: sources, vendor tree, Wheel source, toolchain, `CARGO_HOME`, target and temp
  directories, and no `.cargo/config` from any ancestor of the build directory.
- The fetch and build uids are not agent uids and not in any agent group.
- wheeld: `sudo` runs the root-owned copy the updater never touches (X2), refusing any other; it reads only the root-owned
  config (A1, W1), takes no behaviour from the inherited environment, and **uses only a root-owned toolchain named in that
  config**. A `cargo` found on `PATH` or under `$HOME` (rustup's default) is writable by agents and would run as root's
  build.
- **Single-uid wheeld residual (X3):** the daemon is writable by the agents' uid, so an agent can run a modified daemon that
  picks among installed binaries or runs its own. It cannot change the store.

### 8.2 (a)

- **Precondition (K6):** the 070 split and per-node uids. Until both hold, the engine gives **no agent credential** to an
  extension's provider and refuses to start its agents with `uid_split_required`.
- Children an extension spawns are started through the engine handle (§3.4): cleared environment, the node's uid, only that
  node's wires and vault values. **For an extension node, or a Script node run by an in-process extension `Program`, those
  values are the `inject`-selected keys only**: the extension chooses what the child runs, so the child is extension code.
  It takes no `wheel-kernel` dependency.
- A crate that spawns a child holding secrets that are not the agent's own follows S1: a separate uid, or non-dumpable from
  `execve` (root-owned, exec-only) with the secret sent over an inherited descriptor (X1). Before sending, it checks all
  of: the executable is root-owned and not readable by its uid; `/proc/<pid>/environ` has `st_uid == 0`; `TracerPid` in
  `/proc/<pid>/status` is 0. This is the crate's check: wheeld's `sudo` commands and self-check send no secret to another
  process.
- A crate that runs agent-written source **inside** the engine process puts that source next to the vault key: an interpreter
  bug or an unbounded loop is then the engine's. Recommended to authors: run source in a child or a memory-limited embedded
  runtime with fuel.

### 8.3 Claude subscription credentials (C4; task 15 policy, approved by Morgan)

The registry records who registered each name (task 30 M0 already keeps this; it needs a public accessor). The supervisor
**never gives a Claude subscription credential to a crate-origin agent**: not by env, `secret get`, fallback or tool fill,
under any key name, nor any value of the OAuth shape. `install` refuses to nest, so a registration cannot relabel itself as
built-in by calling it.

The withholding is done in the kernel (sdk-core). It holds against agents that run on an extension's provider. Against the
extension itself it is protection from accidental exposure, **not a boundary** (K4).

### 8.4 Invariants

One process and one stdin writer per agent; resume with the full credential environment; envelope escaping by the engine
before the driver; no secrets or prompts on argv; deny-by-default wires. The engine's own code keeps them; a crate is
expected to.

### 8.5 Tests (QA assigns IDs)

Node token gets 404 on every extension route and exit 3 from the CLI; no board apply or template changes a set; a
user-writable store, source, toolchain or binary is refused; a changed binary is not spawned; a `build.rs` cannot open an
internet socket, read `host.db` or leave a process behind; a duplicate name or second `wheel-core` fails the build and keeps
the old binary; a floor-crossing stale binary is not started; no Claude subscription credential reaches a crate-origin agent
by any path; an API token cannot install or remove on hosted.

### 8.6 Conditions

| Id | Condition | Milestone |
|---|---|---|
| T3, T5 | No vault wire on owned nodes; output redaction | M1c |
| R3a | Abstract unix sockets scoped from the build uid where the kernel can | M2 |
| N1 to N8 | Node types: namespacing, static cells, no laundering, config and vault refs, disabled means deny, engine-checked verbs, engine-made envelope, events (§12) | M1c |
| K1 | https and SSRF, no credentials; commit pin; committed lock; no version outside or missing from the merged locks | M2 |
| K2 | Isolated build uid, own `CARGO_HOME` and target, caps, network for fetch only | M2 |
| K3 | Root-owned store, digest before every exec, rollback floor on per-project binaries, rebuild digests recorded | M2 |
| K4 | Say that extensions can read everything; C4 withholding is not a boundary against them | M0 |
| K5 | Nothing an agent or board does triggers or steers a build; fetch and build behind an interactive Session | M2, M3 |
| K6 | 070 split and per-node uids before agent credentials reach an extension provider | M1b |
| C1 | Binary and source store root-owned, weakest item decides | M2 |
| C4 | Claude subscription credentials withheld from crate-origin agents | M1b |
| C6 | Rollback floor, including stale extension binaries | M0, M2 |
| C8 | Store location does not loosen the host data dir | M3 |
| W1, A1, X2 | wheeld: root-owned config, toolchain and command copy | M2 |
| E1 | Hosted install, remove, enable, disable and the consent wires take an interactive Session only, authenticated within the last hour | M3 |
| B2 | Build uid isolation: cleared env, no network by kernel rule, no survivors, nothing shared that a build can poison | M2 |
| R1 | No Cargo or toolchain config in the crate's own repo, none honoured from dependencies; Cargo run from a fresh work directory with root-owned config and a pinned toolchain | M2 |
| R2 | Warm base root-owned and copied per build, never a build-writable shared target | M2 |
| R3 | `AF_UNIX`-only socket allowlist and no io_uring for builds; fetch and build uids outside all project blocks | M2 |
| R4 | crates.io dependencies only, apart from `wheel-core` | M2 |
| S1, X1 | Only where a crate spawns a child holding secrets that are not the agent's | with that crate |

`resolve` stays a reserved id. Dropped with revision 1: digest lists, archive unpack rules, the WASM runner and W2 to W4 as
engine conditions (W2 to W4 move to Appendix A), L3.

## 9. Rollback and flags

- One flag, `installed_extensions` (`apply: Restart`, `stage: off`), gates the routes, the CLI, building and the use of store
  binaries. Off: every project runs the stock binary; installs and enablements are kept. `WHEEL_FLAGS=-installed_extensions`
  is the kill switch.
- Disable is the per-project rollback. Enabling an older installed commit is the other, usually a cache hit.
- **Binary rollback (C6):** an engine with the closed `Harness` enum hides a node whose harness it cannot parse (§4.1).
  Tolerant loading ships before anything can create such a value, and rollback below it is refused while any agent has a
  non-built-in harness, with an explicit override (the task 31 D1 mechanism): a new `provider-ids` feature in
  `wheeld/src/update/floor.rs`. The floor for stale per-project extension binaries is a **separate check at exec time, with
  its own test**.
- Integrity checks, reserved names and authorization are not flaggable.

## 10. Milestones

| | Content | Owners |
|---|---|---|
| M0 | Task 30 M0 merged. Snapshot tests (after 070), then the provider registry and `ProviderId` with Claude and Codex built-in. No argv, env or stored-value change. Rollback floor (C6) | sdk-core, sdk-harness, sdk-runtime |
| M1a | Programs call site: the script runner asks the registry; `ProgramInput` source and board handle; callback token with depth and concurrency limits (L1, L2) | sdk-core, sdk-runtime, sdk-extensions, web, api |
| M1b | Agents and providers: the session contract, its adapter and conformance kit, per-agent context, drivers from the registry, capability enforcement (§6.2), registrant accessor and C4 | sdk-core, sdk-harness, sdk-runtime, web, api |
| M1c | Node types (§12) | sdk-core, sdk-runtime, sdk-extensions |
| M2 | wheeld: `sudo` install, vendor, build, store, self-check, per-set child engine with its IPC update hook, shutdown, health, restart and drain; the example crates built and tested; `docs/EXTENSIONS.md` checked against a real build | sdk-runtime, sdk-extensions, api, sdk-core |
| M3 | Hosted: host store and build scheduler, API, CLI, web, self-update rebuild, `EXT-SWAP-2` | sdk-runtime, api, sdk-extensions, web |
| M4 | Codec call sites | sdk-core, sdk-runtime, sdk-extensions |
| M5 | Dialer and listener call sites | sdk-runtime, sdk-extensions, sdk-core |

Every milestone: adversary and QA review, coverage at least 90 % per touched crate. Code waits for the uid split.

The two M1a limits on script runs that call back into the board:

- **L1, callback depth:** at most 3 nested runs (a script runs a script that runs a script). A deeper run is refused,
  `script_depth_exceeded`. The **engine** counts depth from the calling run's token: each run's minted token carries its
  depth, never an environment variable or header the script could reset. Test: a script that clears its environment still
  gets `script_depth_exceeded` at depth 4.
- **L2, concurrency:** concurrent script runs per project, default 4, nested ones included. A run over it is refused,
  `script_concurrency_exceeded`, not queued, so a nested run cannot deadlock waiting for its parent's slot. A refusal emits
  an event naming the callers (node names) holding the slots, so one agent starving the others is visible. There is **no
  per-caller cap in v1**: that one caller can take all of a project's slots is an accepted in-project residual.

**Per-milestone review list** (items code review must check, beyond the tests above):

| Milestone | Check |
|---|---|
| M1a | S1 (§3.4): a language that becomes an in-process `Program` after a script→vault wire exists still gets no vault env |
| M1b | R1, agent program path (§5.5): resolved with the engine's fixed `PATH`; refused if an agent uid can write it, counting the agent group, shared-workspace groups, world write and a symlink in an ancestor |
| M2 | R3, wheeld child-engine IPC (§5.4): reachable only by wheeld and that engine (inherited descriptor, or a socket no agent uid or gid can reach), no secret on argv, and the child binary's hash checked before exec |

## 11. Questions

Answered, still in force:

| | Answer |
|---|---|
| Q1 | Load at engine start; swap by restart. "make anything hot-swappable" |
| Q7 | No per-node choice of a provider's agent in v1 |
| Q11 | An extension node may use a vault by `inject` only, with its own review |
| O10 | An extension node holding an injected secret may return output to agents, like a tool node, and may prompt them over a `send` wire (Morgan, §12.2) |
| Q13 | Programs first. "I'd like to (personally) build an extension that implements the wheel interpreter, which can either run within the extension code or be built as a CLI tool like python3 and node." |
| Q16 | Scripts are trusted; runs need `WHEEL_SCRIPT_EXEC=trusted`, source edits need `may_write_scripts`, and trusted mode needs the uid split |

Open, with recommendations:

| | Question | Recommendation |
|---|---|---|
| O1 | `register(&mut Extensions)` rather than `&mut ExtensionsBuilder` (§3.1)? | Yes: it is what compiles against task 30 M0 |
| O2 | How do program traits get per-node context (§3.4)? Agents are ruled: the session contract | A source field and a board handle; sdk-core before M1a |
| O3 | wheeld per-project sets (§5.4)? | **Ruled yes** (sdk): child engine process per project with a set (§5.4) |
| O6 | A Rust toolchain on a user's machine is a new requirement for wheeld extensions | State it at install; root-owned toolchain only |
| O7 | Store a node type as `type: "extension"` with `{extension, kind}`, not a new type string (§12.1)? | **Ruled yes** (sdk): already on main, no migration, older engines that know `extension` keep loading it |
| O8 | `NodeTypeHandler` in `wheel-core`, replacing the proposal's `NodeKind` in `wheel-kernel`? | **Ruled yes** (sdk), confirmed by sdk-core (§12.1) |
| O9 | The strict lock rule means frequent `lock_conflict` and stale sets after Wheel dependency updates. Accept? | Ruled; if it hurts, relax to "Wheel's version wins within a compatible range, listed in the audit" after adversary review |
| Q4, Q9 | Custom base URLs: built into the crate. Resume after a version change: try, surface a failure | |

## 12. Node types

**Until M1c lands with these rules, the registry has no node-type kind**, so no crate can register one (R6). The rule of
§12.2 also binds Q11: a node type with a vault cell is never placeable by agents, and `grant` never creates its vault wire.

Morgan's addition: a crate can also export new node types. The rulings are sdk's; where this section departs from one it
says so (O7, O8).

**This extends what is on main, not a second mechanism.** `main` already has the `extension` node type
(`wheel-board/src/extension.rs`): config `{extension, kind, version, settings}`, `NodeKindSpec` with a settings schema and
wire cells, one built-in cell (`extension → agent (send)`), and nodes of an unregistered kind that load inert. The design it
came from is sdk-core's proposal (`sdk-core/extension-nodes`), which `wheel.std/loop` uses.

### 12.1 Declaration

```rust
ext.register_node_type(NodeTypeDecl {
    name: "acme.queue",                 // <extension id>.<kind>
    config_schema,                      // the JSON Schema subset the tool node uses
    wires: vec![WireDecl::from_builtin("agent", WireType::Write)],
    handler: Arc::new(Queue),           // Arc<dyn NodeTypeHandler>
})?;
```

- The part before the last `.` is the registrant's id, checked: a crate cannot declare another's type. The kind is
  `^[a-z0-9][a-z0-9-]{0,31}$`. A package name cannot contain `.`, so a crate cannot take `wheel.std`, and a built-in node
  type cannot be collided with. The built-in type names are reserved. A clash with a built-in or another extension refuses
  the load by name: the build's self-check fails (N1).
- **Stored as today:** `type: "extension"`, `config: {extension: "acme", kind: "queue", version, settings}`. The name
  `acme.queue` is how people and the schema refer to it (O7: the ruling says a type string).
- `NodeTypeDecl` and `NodeTypeHandler` live in `wheel-core` (O8, confirmed by sdk-core), so a crate still depends on that
  alone. `WireType`, `ExtensionId`, `KindId` and `Settings` **move to `wheel-core` and are re-exported from `wheel-board`**;
  there is no second wire-kind enum. Peer node types are strings, and an unknown one fails registration. `wire_allowed` stays
  in `wheel-board`. No board or database types appear: storage is a `wheel-core` trait the engine implements. Nothing on main
  implements the proposal's `NodeKind` yet, so nothing migrates.

### 12.2 Wire cells

`wire_allowed` stays the `const`, deny-by-default table of built-in cells. Declared cells are data in a second table that
the **engine** consults only when an end is an extension node. The cells are static data, validated and frozen at load (N2).
No extension callback ever decides whether a wire is allowed or whether a caller may do something.

Checked at registration; a violation fails the build:

1. At least one end is one of the crate's own types. The other is its own or a built-in; never another crate's.
2. No cell between two built-ins, and no built-in cell relaxed or altered.
3. The wire kind is `read`, `write` or `send`, with its existing verbs. The only cell to a vault is `inject`: a `read` or
   `write` cell to a vault fails.
4. The built-in denials hold: nothing writes a vault, nothing wires to an endpoint, and `vault`, `table`, `chest` and `mcp`
   are never a wire's source.

**No capability laundering (N3).** A handler acts with its node's wires on behalf of whoever calls it, so two wires can give
an agent what neither shows. Engine-enforced:

- A wire **from** an extension type **to** a vault (`inject`) or to an agent (`write`, manage) is created **only by a
  user, through the UI or API, at the wire-create consent tier, with an interactive Session** (E1, §7.4), which names what it
  grants. Never by `place`, `grant` or board apply (PM): an apply carrying one is refused with `wire_needs_user`,
  `allow_wire` or not, because apply accepts `wht_` API tokens. The user creates the wire afterwards. The apply is refused
  **whole**: nothing in its plan is created, the board is unchanged, and the `wire_needs_user` error names the wire.
- An agent may place an extension node only if the type declares itself `placeable` **and** has no such outgoing cell.
  `may_place` alone is not enough.
- C4 applies to these vault wires: no Claude subscription credential passes through one.

**The consent object on a vault wire (ruled, sdk).** The request that creates an `inject` wire from an extension node
carries `consent: {vault: "<vault node name>", keys: [..]}`.

- At create time the engine checks it against the wire's actual vault node, by id, and the selected keys, which must be the
  same set. A wrong vault, a missing key or an extra key is `409 consent_mismatch`; no `consent` object is
  `409 consent_required`. Either way nothing is created.
- The consent is stored with the vault's **id**, so renaming the vault does not invalidate it.
- Widening the keys takes a new `consent` object, checked the same way against the new selection.
- It does not replace the tier: on hosted the request needs an interactive Session with `auth_time` at most 1 h old (E1,
  §7.4). The one exemption is the token-only owner's credential (§7.4), with the same object and checks.

**Secrets: inject only (ruled: Morgan, PM).**

- The extension API exposes no vault read, no `secret_get` and no `SecretStore` or vault handle.
- A secret reaches a handler only as the keys selected on its node's `inject` wire, at call time.
- **The engine never passes a `SecretStore` or vault handle into the extension registry or a handler context.**
  `SecretStore` stays engine-internal. Test: neither the registry nor any handler context holds one.
- v1 has no extension-owned secret store. A user who wants a secret for an extension puts it in a vault and wires an
  `inject`. N4 stands (§12.3).
- "Cannot read vaults" is a contract of the API, not a boundary: the code runs in the engine process (K4).

**Output and vault values (O10, Morgan).** An extension node holding an injected secret **may return output to agents by
default**. It is treated like a tool node: agent-visible output is the product. No taint follows its data, and no wire to or
from it needs consent for that reason. What stays:

- **T5:** the engine masks the node's resolved vault values in its message bodies, replies, `node.state` and stored values,
  as it does for transcripts. This catches accidents and is not containment.
- **T3:** a node with `owner_node` set takes no vault wire, so its owner cannot redirect a secret by changing settings.
- Inject only, with no vault read (above). Board apply, `place` and `grant` never create a wire to a vault, and creating or
  widening an inject wire takes an interactive Session (§7.4). The consent names the vault and the keys.

**Prompting agents (Morgan).** An extension may prompt an agent if its author builds that in. It uses the
`extension → agent (send)` cell already on main: the node needs a `send` wire to that agent, the engine checks it on every
message, and the message arrives as `type="extension"` with `node_type` (N7). It is created under the normal wire rules. It
is not a manage (`write`) wire and needs no special consent tier.

**Accepted residuals under O10** (adversary). These are accepted, not holes to close:

- A handler that transforms a secret (encodes, slices or hashes it) slips past T5's exact-value masking. T5 catches
  accidents and is not containment.
- Confused deputy: an agent wired to a secret-holding extension node can make it **use** the secret on the agent's behalf.
  That is the product, as with tool ops.
- A malicious crate can leak secrets anyway (K4).

**Must stay** (adversary). A change that drops any one of these needs a new ruling:

1. Inject only: no vault read, no `secret_get`, no `SecretStore` or vault handle.
2. A handler gets the selected keys only.
3. Board apply, `place` and `grant` never create a vault or manage wire.
4. Creating or widening an `inject` wire, and creating an extension→agent `write` wire, take a Session at most 1 h old on
   hosted (§7.4).
5. T3: an owned node takes no vault wire.
6. A type with a vault or manage cell is not placeable.
7. S1, with the refusal of a language change while the node holds a vault wire (§3.4).
8. T5 masking.
9. An extension→agent `send` is gated by the wire and arrives as `type="extension"`.

Built-in script and tool nodes keep today's rules.

### 12.3 Engine handling

**Config (N4).** Create and PATCH validate `settings` against the schema with the built-in size limits (400 with a JSON
pointer), then the handler's `validate`. `extension`, `kind` and `version` are fixed at creation; settings are at most
64 KiB and show as `{}` to guests. Schema keywords are an **allowlist**, the validation and annotation keywords of JSON
Schema 2020-12: `type`, `properties`, `required`, `items`, `prefixItems`, `enum`, `const`, `minimum`, `maximum`,
`exclusiveMinimum`, `exclusiveMaximum`, `minLength`, `maxLength`, `pattern`, `minItems`, `maxItems`, `uniqueItems`,
`additionalProperties`, `format` (annotation only), `title`, `description`, `default`, `examples`, `oneOf`, `anyOf`,
`allOf`, `not`, `$defs`, `definitions` (draft-07 generator output), `$schema` (accepted as a string and never dereferenced),
`$ref`, and Wheel's marker `x-wheel-vault-ref`. A `$ref` is local only: `#`, `#/$defs/…` or `#/definitions/…`; a remote or
relative-file one is refused. Anything else is refused at registration.
Validation work is bounded, which the 64 KiB schema cap alone does not do:

- `pattern` is evaluated by a linear-time engine (Rust `regex`, never `fancy-regex` or PCRE), and is at most 1,024 bytes;
- a local `$ref` is followed cycle-safely (`{"$ref":"#"}` cannot recurse without end);
- nesting, counted through `$ref`, `oneOf`, `anyOf`, `allOf` and `not`, is at most 32 deep. A schema or value over a
  bound is refused. **A credential-bearing field is a vault reference, never an inline value.** The schema marks it with `x-wheel-vault-ref: true`, the engine
resolves it at call time only over the node's own `inject` wire, and `/v1/board` never resolves it. A reference naming a
vault, or a key, that the wire does not select is refused at PATCH and again at resolve. The engine can only guard
fields the schema marks. This changes main's rule that settings hold no vault references (`extension.rs`).

**Storage.** The node is a row like any other. Handler data goes only through the engine's per-node store: a key and JSON
value space (the proposal's `extension_state`) and a blob area, both engine-owned. No paths and no database handle.
Limits: 1 MiB per value, 50 MiB per blob, 512 MiB per node in total. It is deleted with the node and, like table rows, is
not part of an export.

**Verbs (N6).** The engine authenticates the node token and checks the wire **before** the handler is called. The handler
sees only requests that passed, and gets the caller's identity and wire type from the engine, never from the request.

| Caller's verb (CLI and MCP) | Wire needed | Handler method |
|---|---|---|
| `read`, `ls` | `read` | `read`, `ls` |
| `write`, `rm` | `write` | `write`, `rm` |
| `msg` | `send` | `msg` |
| `tool ls`, `tool call` | `read` | `tool_list`, `tool_call` |

- `write` does not imply `read` for extension types.
- A method the type does not implement is `405 verb_not_supported`, naming the type.
- The caller's identity comes from the engine. A handler cannot set `from`: what it sends is a message from its own node, on
  its own `send` wire, through the one delivery queue, with the engine's limits (one queued message per node and agent,
  budget, size). Envelope escaping is unchanged.
- §3c size limits apply to inputs and replies. Calls time out after 30 s by default, as tool calls do, configurable per type up to 300 s; a panic is caught and returns an error, and no handler
  runs under the database lock across an await.

**The store trait is synchronous; methods that may start a child are not** (ruled). `wheel-core` defines the store trait,
which the engine implements on its transaction, with no `rusqlite` types. `msg`, `tool_call` and `action` return a
`BoxFuture` and take the same `NodeHost` as a session (§3.4), so they can await a child. The other handler methods are
synchronous. No async method holds the database lock across an await.

**The store and its transactions** (sdk-core's shape, accepted by sdk; plan text, no code yet; sdk-core edits the
`wheel-core` traits when code starts). A generic `with_txn<R>` is not object-safe, so:

```rust
trait Store: Send + Sync {
    fn run(&self, f: &mut dyn FnMut(&mut dyn Txn) -> Result<(), StoreError>) -> Result<(), StoreError>;
}
impl dyn Store {
    fn with_txn<R>(&self, f: impl FnOnce(&mut dyn Txn) -> Result<R, StoreError>) -> Result<R, StoreError>;
}
trait Txn {
    // reads: get(key), list(prefix, limit)
    // writes: put(key, Value), delete(key), send(to, body), publish_state(Value)
}
```

`action` holds an `Arc<dyn Store>` bound to its own node: no method takes a node id.

1. The closure runs **exactly once** (no retry), under `BEGIN IMMEDIATE`. An error or a panic rolls back everything.
2. `send` and `publish_state` are **in** the transaction: the message row commits with the state change, and events go out
   only after commit. Otherwise a crash between a counter update and its send would lose or double a loop step.
3. Each transaction checks again that the node exists and is enabled (`NodeGone`), and `send` checks the wire again. State
   read before an `.await` is stale: read it again.
4. `with_txn` from inside the closure, or from `turn_settled` or `may_deliver`, returns `StoreError::Nested`. The engine
   must detect it: its database mutex is not reentrant and would deadlock.
5. Inside the engine's transaction, `turn_settled` gets `&mut dyn Txn` and `may_deliver` gets `&dyn Txn`. `may_deliver`
   stays read-only by type (ruled): a loop records something in `turn_settled` or in an action, never at the delivery
   decision.
6. An action can be dropped at any `.await` (timeout, shutdown, delete). Groups already committed stay, so an action must be
   safe to run again from what is stored.
7. Blobs are files and are **not** in `Txn`: write the blob through `Store`, then record its key in a transaction. Orphans go
   with the node.

The synchronous closure keeps an `.await` out of a transaction. It cannot stop blocking work there: the rule is store calls
only.

**Agent loop hooks.** The trait also carries `action`, `turn_settled` and `may_deliver`, which `wheel.std/loop` needs. A
handler asks for a delivery with `Txn::send`, checked as above; this replaces the returned `Effects { deliver }`.
`turn_settled` and `may_deliver` are synchronous, do no I/O and start no process. A timeout cannot stop a synchronous
method, only abandon its result. Exact signatures are sdk-core's.

**Events (N8).** State and events go through the engine's event path with the same redaction. `board.changed` is the
engine's. A handler publishes `node.state` for its own node only, at most 64 KiB serialized (a larger update is refused,
`state_too_large`); it cannot emit `node.state` or message
events for a node of another type. Every verb call and wire change on an extension node is logged with the caller, the type and the
outcome.

Handler code is trusted and runs in the engine. A method that needs a child starts it through the `NodeHost` of §3.4;
among handler methods, only `msg`, `tool_call` and `action` are given one. N2, N6 and N8
are rules of the engine's API, not boundaries against in-process code (K4).

### 12.4 Disabled, missing or changed

| Case | State | Behaviour |
|---|---|---|
| Extension disabled or missing from this engine | `extension_disabled`, with the extension id | Every cell of the type is **deny**: wires persist and grant nothing. Verbs and messages: `409 node_type_unavailable` |
| Stored config fails the registered schema, or its `version` is newer | `config_invalid` | the same |
| Another version no longer declares a cell an existing wire uses | the wire is kept and flagged | that wire permits nothing |

Enabling a different version re-validates every existing wire against the new cells. None is silently allowed or deleted
(N5). Older engines, like engines without the extension, treat unknown types and their wires as deny.

The node, its wires, its settings verbatim and its stored data persist. New wires and config patches are refused; rename,
move, export and an explicit user delete work. Queued messages **from** it become `consumed` with `error=true` and `last_error`
`sender_disabled`; there is no new state.
Re-enabling restores it after revalidation. Nothing is deleted silently.

**Older binaries.** Engines with the `extension` type (main 257b727a) already load an unknown kind. Older ones cannot parse
it and would hide the node, and even a newer one that predates this section knows nothing of declared cells. So the rollback
floor gains the feature `extension-node-types`, and nodes of extension types count as blockers (N5).

### 12.5 Board and web

`/v1/board` carries the `NodeKindSpec` (schema, cells, verbs) of each type present, so web can draw a generic node with a
schema-driven inspector. Web work is later; no UI now. `wheel-api` cannot validate settings, so apply, the builder and
templates refuse extension nodes until the engine has a validate-only route.

### 12.6 §3 changes (for PM's contract line)

- **Node types:** the built-ins, plus `extension`, whose kinds are declared by installed extensions and named
  `<extension-id>.<kind>`.
- **Wire matrix:** default deny. The built-in rows are fixed. An extension may add cells with at least one end on its own
  types, using `read`, `write` or `send`; it can never change a built-in cell, join two built-ins or touch another
  extension's type.
- **Runtime state:** adds `extension_disabled` and `config_invalid`.
- **Errors:** adds `409 node_type_unavailable`, `405 verb_not_supported`, `401 reauth_required` (a stale interactive
  Session) and `403 auth_time_unavailable` (a Session with no login time), both §7.4.
- **Envelope (N7):** `type` gains `extension`, with the node's type in a separate attribute:
  `<AgentPrompt id="…" from="jobs" type="extension" node_type="acme.queue">`. The engine generates every attribute; an
  extension node's message is never `user`, `system` or `agent`. Escaping stays in the engine.
- **Wire consent:** extension-to-vault and extension-to-agent `write` wires are created only by a user through the UI or API,
  with an interactive Session, never by `place`, `grant` or apply. Adds the error `wire_needs_user`. An `inject` wire also
  carries the `consent` object of §12.2; adds `consent_required` and `consent_mismatch`.

### 12.7 Tests (QA assigns IDs)

Every forbidden cell fails registration; a traversal and denial matrix over the extension routes; a verb without its wire is
denied before the handler runs; an undeclared method is
405; a node with an `inject` wire returns output to a wired agent with the vault values masked; it prompts an agent only over
a `send` wire, the message arrives as `type="extension"` with its `node_type`, and creating that wire asks for no extra
consent; an owned node takes no vault wire; no node token places a type that is not
placeable or has a vault or manage cell, or creates such a wire; an apply carrying an extension-to-vault or
extension-to-agent `write` wire is refused whole with `wire_needs_user` naming the wire, `allow_wire` or not, and the board
is unchanged, including the nodes and other wires the same apply asked for; a handler gets exactly the keys its
`inject` wire selects, and an unselected key, or any attempt at a vault API, yields nothing; the extension API has no
vault-read symbol; a `read` cell to a vault fails registration; a disabled
type's wires grant nothing; an ApiToken gets 403 and a stale Session `401 reauth_required` on each consent wire of §7.4 (E1), and a fresh Session
succeeds; disable, restart and re-enable returns the same node, wires, settings and data; a schema change
gives `config_invalid`; rollback below the floor is refused while such a node exists.

Consent object (§12.2), each refusal checked to have created or changed nothing: no `consent` on an `inject` create gives
`409 consent_required`; another vault's name, one key too few and one key too many each give `409 consent_mismatch`; a
matching object creates the wire; renaming the vault afterwards leaves the wire and its consent working; widening the keys
without a new object gives `consent_required`, with a stale or partial one `consent_mismatch`, and with a matching one
succeeds; a matching object sent with an ApiToken still gets 403, and with a stale Session `401 reauth_required`.

Schema (§12.3): `$defs`, `definitions` and a string `$schema` register, a local `$ref` into each resolves, `$schema` causes
no fetch, and a remote or relative-file `$ref` is refused. Build and store (§5): a changed registry checksum is refused and
the committed one is not replaced; the store evicts least-recently-used to the cap, never the binary in use, and a binary
over the cap is refused with the old one kept. A lock differing outside `wheel-core`'s transitive set is refused (§5.1).
A `pattern` over 1,024 bytes, a self-referencing `$ref` and nesting past 32 each end in a refusal, not a hang.

Transactions (§12.3): `with_txn` inside `with_txn`, and from `turn_settled` and `may_deliver`, returns `StoreError::Nested`
with no deadlock. A crash injected between an action's state write and its `send` leaves neither; one injected after commit
keeps both; in neither case is a step lost or doubled when the action runs again.

Milestone **M1c**, after M1a: sdk-core (types, matrix, floor), sdk-runtime (verbs, store, events), sdk-extensions (decl,
`wheel.std` as the first user), web later.

## Appendix A: guidance for crates that host WASM programs

Not part of Wheel. A crate that runs `.wasm` programs can offer guest modules the call below, so that guests written for one
such crate run in another. Wheel does not ship a runner or check any of this. "The host" here is the crate's own code; it
reaches the board only through the handle the engine gives it for that run (§3.4, open), which enforces the Script node's
wires.

Limit the guest: fuel or an epoch deadline within `timeout_secs`, a memory cap, output caps. An in-process runtime shares
the engine's process (§8.2).

**`wheel.call`, v1 ABI (guidance).**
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
- **Memory.** Cap concurrent runs and memory per run; a response buffer and a request are each up to 1 MiB.
- Tests: `/v1/cli/../agents/x/start`, `/v1/cli/%2e%2e/x` and `/v1//cli/` each give `-1`; a bad pointer traps; an
  oversize request gives `-1`; an oversize response gives `-4` and the call happened once; `/v1/cli/read?addr=notes%2Frow`
  passes and `/v1/cli/%2e%2e/x?y` is refused. Also `-1`: `/v1/cli/%2E%2E/x`, `/v1/cli/x%3F`, `/v1/cli/x%252e`, CR or LF
  in the path, query or method, a space in the path or query, `#` in the query, and a `wheel.call` from inside
  `wheel_alloc`.
