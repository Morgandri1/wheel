# Task 30: extension-provided Script languages

Owner of this plan: sdk. Status: **M0 CLEARED** by adversary at 3e81f91. This revision adds the three M1 tightenings
from that review (R3a–R3c). Earlier review items R1–R7 are marked below with their milestone.
Base: `main` d976503. Related plans: task 26 `docs/plans/sandbox-drivers.md` (plan of record on
`pm/task26-plan-final` 9d40feb) owns the script execution gate; task 28 `docs/plans/releases-and-flags.md` owns flags.

## 1. Goal

Morgan's direction: extensions can change how the engine works without changing engine code. The first external
case is **ObjScript as a Script-node language**. Morgan confirmed its shape: an interpreter plus a source file, run once
per call. That is the same shape as python/ts/js today, so one small hook covers it. A long-running language server or
database is **out of scope**. It would need a different hook and a new plan.

## 2. What is hardcoded today (main d976503)

| Where | What |
|---|---|
| `crates/wheel-board/src/node.rs:372` | `enum ScriptLanguage { Python, Ts, Js }` and `main_file()`. This is the closed list in the Script node config. |
| `crates/wheel-engine/src/api/script_routes.rs:181` | The live runner maps language → interpreter + argv itself, bypassing the `Program` primitive and the registry |
| `crates/wheel-engine/src/adapters.rs:166`, `adapters/programs.rs:102` | The discovery list behind `GET /v1/primitives` `programs` |
| `crates/wheel-std-extensions/src/adapters/program.rs:57` | A second language → command table (`CommandProgram`) |
| `docs/schema/node*.json`, `web/src/lib/schema` (`SCRIPT_LANGUAGES`, `script-panel.tsx` editor mode), `builder_prompt.md:272`, `docs/PROTOCOL.md` | The enum, restated |

The `wheel_core::Program` primitive already takes `language: String`. The gap is the board config, the runner and the
fact that nothing outside `wheel-engine` can add to the registry: `EngineComponents::new` builds its own
`Extensions` (`adapters.rs:72`).

## 3. Design

### M0: the extension entry point (shared prerequisite for every extension)

- An extension is a Rust crate compiled into an engine binary, with **static linking only**. There is no `dlopen`, no
  loading at runtime, and no registration from a board, an agent or an API call. Extension code carries the engine's
  own trust. It reaches production only through a reviewed build of the image.
- `wheel_engine::EngineBuilder` takes registration functions (`fn(&mut wheel_core::Extensions) -> Result<()>`)
  and then runs exactly what `wheel-engine`'s `main` runs today. The stock `main` becomes `EngineBuilder::default().run()`
  and registers the standard extensions through the same path, so built-ins have no private route.
- wheeld's embedded runner and the host's spawn of the `wheel-engine` binary use the same builder. A deployment with
  extensions ships its own binary under the name `wheel-engine` in its image. The spawn contract (§4b) is unchanged.
- The registry is **frozen** once the engine starts serving (it's `Arc`-shared, with no mutation API afterwards). A duplicate
  name for any registered kind (language, codec, dialer, listener, agent source) is a **startup error** that names both
  registrants. Nothing silently overrides anything.
- Tests: an out-of-crate test extension registers a codec and a language, and both appear in `GET /v1/primitives`. A
  duplicate name fails startup with exit ≠ 0 and a one-line reason. After `serve`, the registry can't be changed
  (shown at the type level).
- Owners: **sdk-runtime** (`EngineBuilder`, `main`, wheeld embedding); **sdk-core** (any `Extensions` API change in
  wheel-core, such as freezing and duplicate errors).

### M1: the language hook, with the engine owning the spawn

- A wheel-core trait (name to be fixed by sdk-core, e.g. `ScriptLanguage`):
  - `id() -> &str`, matching `^[a-z][a-z0-9-]{0,31}$`, checked at registration;
  - `main_file() -> &str`, a bare file name (no `/`, no `..`, not hidden), checked at registration;
  - `command(file: &Path) -> LanguageCommand { program, argv_before_file, argv_after_file }`, which returns **data only**.
- **The interpreter path is pinned when the registry freezes, never looked up on PATH at run time (adversary R1).**
  - `wheel-kernel` `child_command` passes the engine's inherited `PATH` to the child (`spawn.rs:70-77`). On wheeld or
    dev hosts that is the operator's shell `PATH`, and per-project tool dirs may join it later.
  - So the engine resolves `program` once, at freeze. A bare name is searched only in the fixed trusted list
    (`wheel_kernel::spawn::DEFAULT_PATH`), never the inherited `PATH`. The result is fully canonicalised, symlinks
    included.
  - The language is **refused at registration** unless the resolved file and every directory above it are root-owned
    and not group- or other-writable. The refusal is logged loudly, and runs of that language get `502 spawn_failed`.
  - The engine stores the absolute path and execs exactly that. The child's own `PATH` is unchanged, for whatever the
    script itself execs.
  - Bare names stay allowed as authoring sugar. They never survive past freeze.
- **Caller args reach the script, never the interpreter (R2).**
  - The engine appends caller args after `argv_after_file`, as today.
  - Required by the trait docs and `docs/EXTENSIONS.md`: a language's fixed argv must end the interpreter's option
    parsing at the file (with `--` or the equivalent).
  - `python3 <file>` and `node [flags] <file>` already stop there.
- **No env from extensions (R4).** `LanguageCommand` carries no env. Adding env would be a plan change, not a trait tweak.
  If it ever happens, it is fixed registration data with a denylist (`LD_*`, `NODE_*`, `PYTHON*`, `PATH`, `TMPDIR`,
  `HOME`, `WHEEL_*`), never caller-influenced.
- **Validated main file names (R5).** `main_file` must also be non-empty, ≤ 64 bytes, free of NUL and control characters,
  and must not be a name the engine itself writes in the scripts dir. This is on top of "no `/`, no `..`, not hidden".
- The extension never sees a `Command` and can't set env, uid, cwd, rlimits or Landlock.
- The **engine** spawns every language through the one spawn function (`child_command`, wheel-kernel `spawn.rs`) under the
  task 26 **script profile**, with env cleared to the allowlist, its own process group, the timeout (1..300 s), the
  output cap and the per-node scripts dir as cwd. These controls exist once, for all languages.
- **The interpreter's own lookup must not reach shared dirs (adversary R3).**
  - node resolves `node_modules` and `package.json` `"type"` from every ancestor of the script's dir. python3 puts the
    script's dir first on `sys.path`.
  - Per-node uids (F007) are no longer the model (task 26). So the rule is enforced through task 26's Landlock profiles.
  - **Every child (R3a).** Every non-engine process runs under some task 26 profile, and no profile may write the
    per-node scripts dir or any of its ancestors. That includes `/data/projects/<id>` itself: `CARGO_HOME`, `ws/` and
    tmp are siblings of `scripts/`, never the project root.
    - The R3b scanner fails on any spawn site that has no profile. So stdio MCP servers, hooks and any profile added later
      fall under this rule automatically, not through a list.
    - Agents reach `scripts/` only through the engine.
  - **No home-based lookup (R3b).** `INHERITED_ENV` has no `HOME`. python3 and node would therefore fall back to the
    passwd home of the shared project uid, which the agent profile may write. python3 would then load user
    site-packages and `usercustomize` from it, and node would load `~/.node_modules` and `~/.node_libraries`. So:
    - the runner sets `HOME` for every script child to a fresh per-run dir that no profile can write, and sets
      `PYTHONNOUSERSITE=1`;
    - argv is unchanged, so the golden test still holds.
  - **Env denylist by pattern (R3c).** No name in `wheel_kernel::spawn::INHERITED_ENV` may match `LD_*`, `NODE_*`,
    `PYTHON*`, `BASH_ENV` or `ENV`, except reviewed exceptions named in the test. Today the only exception is
    `NODE_EXTRA_CA_CERTS`, a CA path.
- python/js/ts become three registrations in wheel-std-extensions, with today's exact argv (`python3`; `node`;
  `node --no-warnings --experimental-strip-types`). The match in `script_routes.rs`, the discovery list and
  `CommandProgram`'s table are **deleted**. The runner, `ScriptProgram` and `/v1/primitives` all read the registry.
- **The gate does not change** (§5). An extension language gets no path around `WHEEL_SCRIPT_EXEC` or the task 26
  predicate.
- Tests:
  - the three built-ins produce byte-identical argv to today's (golden test);
  - a test language runs through the same spawn function and the same profile (task 26 R3b scanner and per-profile behavioural test);
  - an invalid `id` or `main_file` is refused at registration;
  - a missing interpreter returns `502 spawn_failed` naming the program and never falls back to another language;
  - R1: with a project-writable dir first on the engine's `PATH` holding a fake `python3`, the built-in still execs the
    pinned absolute path. An interpreter under a group-writable dir is refused at registration;
  - R2: golden test per registered language. The args `--`, `-e`, `--eval=x` and `-c x` arrive verbatim in the script's
    own argv;
  - R3/R3a: under every child profile, the scripts dir and each ancestor up to `/` are not writable, and that includes
    `/data/projects/<id>`. The scanner fails on any spawn site that has no profile;
  - R3b: a `usercustomize.py` and a `~/.node_modules/x` placed in the agent profile's writable home are not loaded by a
    script run in either built-in language;
  - R3c: the pattern denylist is checked against `INHERITED_ENV`, with `NODE_EXTRA_CA_CERTS` named as the only allowed
    exception. Matching names set in the engine's env do not reach a script child;
  - R5: `main_file` refuses empty, NUL, control characters, over 64 bytes and engine-reserved names.
- Owners: **sdk-core** (trait); **sdk-extensions** (built-in registrations, `program.rs` on the registry);
  **sdk-runtime** (runner and discovery on the registry).

### M2: config becomes a string, validated against the registry

- `ScriptConfig.language` becomes a `String` with the M1 pattern, enforced in wheel-board and in the exported schema.
  `main_file()` leaves wheel-board, because the registry owns it. Existing stored values `"python"`, `"ts"` and `"js"`
  serialize identically, so no migration is needed.
- wheel-board stays pure, with no registry dependency. The **engine** checks the language against its registry on node
  create, patch and board import: an unknown language is a `400 unknown_language` naming it and listing the registered ones.
- A stored node whose language is not registered (the extension was removed, or an engine downgrade) **loads, renders,
  renames and deletes normally, and refuses to run**: `409 language_unavailable` naming it. It never falls back to
  another language. `/v1/board` shows it unchanged.
- Tests:
  - round-trip of the three existing values;
  - an unknown language on create, patch or import gets 400;
  - a stored unknown language loads and its run gets 409;
  - the pattern rejects a bad id in both the schema and wheel-board.
- Owners: **sdk-core** (wheel-board); **sdk-runtime** (engine checks); **sdk** (schema export, PROTOCOL.md).

### M3: schema, web, and a validate-only route

- Web builds the language list from `GET /v1/primitives` `programs` (which already exists). Built-ins keep their labels and
  Monaco modes. An unknown id gets plain-text mode with the id as its label. The generated types change from the enum to
  a string.
- The API cannot know an engine's registry, so board apply can't reject an unknown language before it reaches the
  engine. Add an engine **validate-only** route, `POST /v1/board/validate`, which takes the same body as an apply.
  It returns per-node errors. The API calls it through the host before committing an apply. The same route will later
  cover extension node kinds.
- **Validate is advisory (adversary R6).** The engine re-checks every node on the apply itself (M2), so an engine binary
  swapped between validate and apply still cannot commit an unknown language. Nobody may drop the engine-side check
  "because the API validated".
  - validate has the same body-size limit as apply;
  - it writes nothing: no board change, and no event or log row carrying board content.
- Tests:
  - web lists a test language served by the engine;
  - validate returns `unknown_language` with no write (the board is unchanged before and after);
  - an API apply with an unknown language fails before any write.
- Owners: **web**; **sdk-runtime** (route); **api** (apply calls it); **sdk** (PROTOCOL.md, schema).

## 4. Interpreter delivery

Registering a language does not install its interpreter. The deployment's engine image must contain it, under
the path the extension names. If it is absent, every run fails with `502 spawn_failed`, and nothing else is affected.
An ObjScript deployment therefore needs its interpreter and its extension in the same image build. An extension authoring
note (`docs/EXTENSIONS.md`, M0) says so.

## 5. Script execution gate: unchanged, see task 26

Script nodes cannot run today: `uids_prove_isolation` in `api/script_routes.rs` always refuses, and `WHEEL_SCRIPT_EXEC`
is the operator switch. Task 26 (`sandbox-drivers.md`, "Script execution gate") replaces that predicate with
"this script child is in its own nested Landlock domain under the script profile, and the engine is
non-dumpable (V1)", and keeps unproven ⇒ refuse. This plan **adds nothing to and removes nothing from** that gate.
Every registered language, built-in or extension, goes through the same predicate, because M1 makes the engine the only
spawner. ObjScript therefore runs on a deployment exactly when python does.

## 6. Security notes (for adversary)

- **Trust:** extension code is trusted at the same level as engine code (it's statically linked and reviewed with the build).
  Agents, boards and API callers can choose a language **id** only, never a program, argv, env or file name.
- **The language id is a lookup key, never interpolated into a command.** The pattern bounds it. The file name comes from
  the registration, not from the caller, and is validated.
- **Spawn controls are not overridable:** `LanguageCommand` is data, and the engine builds the process.
  A test asserts that a language cannot add env or change cwd.
- **No silent fallback** for an unknown or unavailable language. Duplicate registrations fail startup.
- **Ingress:** endpoint → script uses the same runner and the same gate. The task 26 V4 scanner covers this spawn path.

## 7. Flags (task 28)

M0–M2 are refactors that keep today's behaviour for the three built-in languages. They introduce no new user-facing
feature, so they are not flagged. A specific extension language (ObjScript) is a new feature in the sense of task 28
§2 rule 1, so its registration is behind its own flag, owned by its extension, and off until it is promoted.
- **The flag gates registration itself (adversary R7).** When the flag is off, the language is absent from the registry,
  not merely hidden.
- It is an `apply: Restart` flag, because the registry freezes at serve and `Live` flags read as off in the engine.
- With the flag off, stored ObjScript nodes take the M2 path: they load normally and their runs get
  `409 language_unavailable`.

## 8. Order and dependencies

M0 → M1 → M2 → M3. M1 needs M0's registry entry. M2 needs M1's registry ids. M3 needs M2's string config. None of them waits
on task 26: the gate stays closed until task 26 lifts it, and these milestones neither open nor close it. Each milestone
is one PR-sized branch per owner, integrated by sdk, then reviewed by adversary and QA, with coverage ≥ 90 % per touched crate.
