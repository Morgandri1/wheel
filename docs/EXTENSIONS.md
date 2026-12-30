# Writing a Wheel extension

> **Not built yet.** Nothing on this page works on a released engine. It
> describes the design in the model-providers plan so that authors can start
> building against it. Each section names the milestone that delivers it.
> Where the plan leaves a detail undefined, this page says **open** or
> **proposed**; do not rely on those.

| Milestone | What you get |
|---|---|
| M1a | Script-node languages compiled into the engine; scripts can call the board |
| M2 | Installed extensions: languages (both shapes), then providers; verified loading |
| M3 | Fetch, the `wheel extension` commands, API routes, web UI, revocation |
| M4 | Codecs |
| M5 | Dialers and listeners |

## 1. What an extension is (M2)

> Not built yet.

A Wheel project is a **board** of **nodes** joined by **wires**. Some nodes are
agents; a **Script node** holds a program that the engine runs on demand. A wire
is a permission: a node can act only on what it is wired to. Each project has
its own **engine**, run by a host that an **operator** administers.

An **installed extension** is a manifest plus one or more archives, each pinned
by SHA-256. It can add:

- **languages** for Script nodes, and
- **model providers**, which run agents.

**An extension is trusted code.** The operator who installs it trusts it as they
trust the engine; Wheel does not try to contain it. Agents are what Wheel treats
as untrusted.

It is never native code inside the engine. Your files run as a child process
(or as a WASM module in a runner process). The engine reads extensions only when
it starts, so installing, enabling or removing one takes one engine restart.

## 2. The manifest (M2)

> Not built yet.

A manifest is a JSON file. Unknown fields are refused.

```json
{
  "manifest_version": 1,
  "id": "acme-models",
  "version": "1.2.0",
  "artifacts": [{
    "platform": "x86_64-unknown-linux-gnu",
    "url": "https://example.com/acme-1.2.0-x86_64-unknown-linux-gnu.tar.gz",
    "sha256": "<64 hex characters>",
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

**Ids.** Extension, provider and agent ids match `^[a-z][a-z0-9-]{0,62}$`.
`resolve` is reserved and cannot be an extension id.

### 2.1 Top level

| Field | Type | Rules |
|---|---|---|
| `manifest_version` | integer | `1`. Checked first, so a newer manifest reports its version rather than an unknown field. |
| `id` | string | The extension id. |
| `version` | string | A semantic version. |
| `artifacts` | array | At least one; one per platform, with a shared entrypoint. |
| `languages` | array | Default empty. See 2.3. |
| `providers` | array | Default empty. See 2.4. At least one of `languages` and `providers` must be non-empty. |
| `codecs`, `dialers`, `listeners` | array | Forward keys. A non-empty one is refused in v1, naming the key and saying it needs a newer engine. |

### 2.2 `artifacts[]`

| Field | Type | Rules |
|---|---|---|
| `platform` | string | Required. `any` for `node` and `wasm`; a platform triple such as `x86_64-unknown-linux-gnu` for `binary`. |
| `url` | string | `https` only. Private, loopback and link-local addresses are refused. |
| `sha256` | string | Of the archive, hex. |
| `size` | integer | Of the archive, in bytes. |
| `runtime` | string | `node`, `binary` or `wasm`. |
| `entrypoint` | string | A relative path inside the archive: no `..`, not absolute, not a link. |

| `runtime` | How it starts |
|---|---|
| `node` | The engine's own `node`, with your entrypoint as its first argument. |
| `binary` | Your entrypoint is executed directly. A file starting `#!` is refused. |
| `wasm` | The engine's WASM runner loads your module. |

A shebang line never chooses the interpreter.

### 2.3 `languages[]`

| Field | Type | Rules |
|---|---|---|
| `id` | string | What a Script node stores as its `language`. It must not be `python`, `js`, `ts` or another extension's; a duplicate refuses the extension. |
| `label` | string | Shown in the UI. |
| `main_file` | string | The file name your source is saved as. A bare name: no `/` or `..`, not hidden, at most 64 bytes, no NUL or control characters, not empty, not a name the engine reserves. |
| `argv_before_file` | array of strings | Fixed arguments before the file. |
| `argv_after_file` | array of strings | Fixed arguments after the file. |

The two lists must end your interpreter's option parsing at or before the file
(usually with `--`), so that a caller's argument can never be read as an option.
There is no templating, and a manifest cannot set environment variables.

### 2.4 `providers[]`

A provider runs agents over [ACP](https://agentclientprotocol.com).

| Field | Type | Rules |
|---|---|---|
| `id` | string | `claude` and `codex` are taken. |
| `label` | string | Shown in the UI. |
| `agents` | array | Not empty. Ids are unique within the provider. |
| `agents[].id` | string | |
| `agents[].protocol` | string | `acp`. `stream-json` is refused for installed extensions. |
| `agents[].args` | array of strings | Appended to the entrypoint. No shell, no placeholders. |
| `default_agent` | string | One of the agent ids. v1 always runs this one. |
| `config_dir_env` | string | Required. The variable the engine sets to the agent's private config directory. A valid name, not a credential name, not reserved (`CLAUDE_CONFIG_DIR` and `CODEX_HOME` are allowed). |
| `credential_keys` | array | `{ "env": name, "kind": kind }`, `kind` for example `api_key`. |
| `engine_env` | array of strings | Other variables your code relies on. They are reserved for your provider's agents; the engine gives them no value. Must not name any provider's credential. |
| `models` | array | `{ "id", "label" }`. Shown only; never used to validate. |

- `probe` is not supported in v1 and is refused if present. An agent counts as
  authenticated when an accepted credential is wired to it.
- You cannot declare `CLAUDE_OAUTH_SESSION` or `CLAUDE_CODE_OAUTH_TOKEN`. The
  engine never gives a Claude subscription credential to an installed provider,
  under any variable name, including an OAuth token stored under another key.
- Login flows and fallback credentials are not available. Credentials come from
  vaults wired to the agent.

**Reserved variable names.** These cannot be used as a credential name,
`engine_env` or `config_dir_env` (apart from the two exceptions above):

- what the engine sets, such as `PATH`, `HOME`, `USER`, `SHELL`, `TMPDIR`,
  `LANG`, `LC_ALL`, `TZ`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `IS_SANDBOX`,
  `CARGO_HOME` and every `WHEEL_*`;
- what changes program loading, such as `LD_*`, `DYLD_*`, `NODE_*`, `PYTHON*`,
  `PERL5*`, `GIT_*`, `SSH_*`, `MALLOC_*`, `BASH_ENV`, `ENV`, `IFS`;
- what redirects traffic: `SSL_CERT_*`, `*_PROXY`, `ANTHROPIC_BASE_URL`,
  `OPENAI_BASE_URL`.

**What your provider must do over ACP.** Protocol version 1 and the system
prompt capability are required; without them the agent fails to start, because
it would run with none of the board's instructions. Without `session/load`, a
resumed agent starts fresh and says so. Cost, usage and limits you report are
displayed but not trusted, and a spending budget cannot be enforced on you.

## 3. Packaging and hashing (M2)

> Not built yet. The commands below work today; nothing consumes their output.

An artifact is a `.tar.gz` that is complete in itself. Bundle your
dependencies: nothing is installed or run when it is fetched.

The archive is refused if it has symlinks, hard links, device files, absolute
or `..` paths, setuid or setgid bits, duplicate entries, or exceeds the size or
file-count caps (sparse files count at their full size). By default the caps are
64 MiB for the archive, 256 MiB unpacked and 10,000 files; the operator can
change them. Installed files become root-owned, mode `0755` or `0644`.

```sh
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
    -cf - bin/ | gzip -n > my-ext-1.0.0.tar.gz   # GNU tar
sha256sum my-ext-1.0.0.tar.gz                    # artifacts[].sha256
wc -c < my-ext-1.0.0.tar.gz                      # artifacts[].size
sha256sum manifest.json                          # what you give the operator
```

Hash `manifest.json` last, and serve the exact bytes you hashed. The operator
types that hash, and it is the whole trust decision: there are no signatures in
v1. Both examples have a `pack.sh` that does all of this.

## 4. Install, enable, disable, revoke (M2 on a single machine, M3 in full)

> Not built yet.

| Who | May |
|---|---|
| Deployment operator | install (fetch), remove |
| Project admin | enable and disable extensions the host already has |
| Agents, scripts, node tokens | nothing: no route, command or tool |

Importing a board never installs or enables anything.

### 4.1 Commands (M3)

```
wheel extension ls [--project <id>]
wheel extension show <id>[@<sha256>]          manifest and file list, to review first
wheel extension fetch <manifest url> --sha256 <hex>
wheel extension enable  <id>@<sha256> --project <id>
wheel extension disable <id> --project <id>
wheel extension rm <id>@<sha256>              refused while any project enables it
```

On a single-user `wheeld`, `enable` and `disable` here return an error that
points to `sudo wheeld extension enable|disable` (4.3).

They use an operator or admin API token, given as `--api-url` /
`WHEEL_API_URL` and `--token-file` / `WHEEL_API_TOKEN_FILE`, never on the
command line. Exit codes: 3 denied, 4 not found, 1 other. Inside a node, without
an operator token file, the command refuses with exit 3.

On a hosted deployment, `fetch` and `rm` do not accept API tokens, which can
sit in a vault. The operator signs in with `wheel login` (M3) and runs them with
that session.

| API route | Purpose |
|---|---|
| `GET`, `POST`, `DELETE /v1/admin/extensions` | list, fetch, remove |
| `GET /v1/projects/:id/extensions` | what a project has |
| `PUT`, `DELETE /v1/projects/:id/extensions/:extension` `{manifest_sha256}` | enable, disable |

### 4.2 What happens on a change

- **Enable and disable** are saved at once. The engine finishes the running
  turn, then restarts once. Queued messages stay queued.
- **Disable** of a provider in use leaves those agents unable to start. Nothing
  is deleted.
- **Upgrade:** each version is a different `id@sha256`, and two can be
  installed together. Enabling the new one for a project replaces the old one
  in a single restart; do not disable first.

### 4.3 A single-user machine running `wheeld` (M2)

`wheeld` run as your own user cannot protect files that the same user can
write, and your agents run as that user. So install extensions as root, like a
system package:

```sh
sudo /usr/local/libexec/wheel/wheeld extension install <manifest url> --sha256 <hex>
sudo /usr/local/libexec/wheel/wheeld extension enable <id>@<sha256> --project <id>
sudo /usr/local/libexec/wheel/wheeld extension disable <id> --project <id>
sudo /usr/local/libexec/wheel/wheeld extension remove <id>@<sha256>
```

- Use the root-owned copy of `wheeld` that the installer places (the path above
  is an example), not the copy that updates itself. To refresh it, run the
  installer again as root.
- As root, these commands refuse to run unless the binary and every directory
  above it are root-owned and not writable by others: `sudo` on a binary an
  agent can write would run the agent's code as root.
- It ignores your user config, `$HOME`, proxy variables and other inherited
  environment, and writes only to the store or the root config.
- The store is then root-owned. Fetch and `rm` through the API or CLI answer
  with an error that says to use `sudo`.
- The store path is read **only** from a root-owned config file, for example
  `/etc/wheel/wheeld.toml` (name and keys: open). The file and its parent
  directories must be root-owned and not writable by your user. Without it, no
  installed extensions load.
- The daemon and its engine still belong to your user, and so to your agents,
  which could run a modified build of them. An agent can then choose among the versions you installed, but cannot add or change
  extension code.

You enable an installed extension with the command above, at every milestone;
the config file's name and keys are open.
`enable` and `disable` tell you to restart `wheeld`; it does not restart
anything itself. On a hosted deployment the host passes
the enabled list to the engine. A change applies when the project's engine next
starts.

**A store owned by your user gives no protection; use the root-owned store.**
`wheeld` refuses to load from one, and from a store with even one file your user
can write. The store path is never read from the environment or your user
config: if it is found in the environment, `wheeld` logs why and loads no
installed extensions.

In containers, the store must be a read-only mount, and the engine must not hold
`CAP_SYS_ADMIN`.

## 5. How a script runs (M1a; installed languages M2)

> Not built yet. In addition, **no Script node runs at all on current engines**
> when scripts would share the engine's user id. A coming change lets the
> operator turn script runs on with `WHEEL_SCRIPT_EXEC=trusted`, and lets only
> agents the operator has given `may_write_scripts` (off by default) create or
> edit script source. The engine will refuse that mode unless agents cannot
> write its database or script directories, and each agent runs as its own user
> id. No engine can yet meet that, so the mode is refused for now.

The command is:

```
<program> <argv_before_file...> <file> <argv_after_file...> <caller args...>
```

For `runtime: node` the program is `node <entrypoint>`.

| | |
|---|---|
| stdin | closed |
| working directory | a directory made for this run; do not write to it |
| environment | cleared to a short allowlist such as `PATH`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR` and certificate paths; nothing from your manifest |
| `HOME` | a per-run directory you cannot write |
| time limit | the node's `timeout_secs`, default 60, at most 300; the whole process group is killed |
| output | stdout and stderr, 1,000,000 bytes each, then truncated |

The caller receives:

```json
{ "stdout": "...", "stderr": "...", "exit_code": 0, "timed_out": false,
  "stdout_truncated": false, "stderr_truncated": false }
```

`exit_code` is `null` if the process was killed. Use exit codes as you would in
any CLI, and write one clear line to stderr when you fail.

### 5.1 Calling the board from a script (M1a)

> Not built yet: today a script is given no token and no engine address.

Each run gets a token limited to **its Script node's wires**. It dies when the
run ends and cannot be reused. It is never an argument or an environment value.
A native interpreter gets it as a file: the environment carries only its path
(`WHEEL_TOKEN_FILE`) and the engine address (`WHEEL_ENGINE_URL`). On a shared
user id, other agents in the project can read that file while the run lasts; an
operator who sets `WHEEL_SCRIPT_EXEC=trusted` accepts this. A WASM module never
holds the token: its runner receives it directly. Other agents cannot read it
where the runner is installed root-owned and execute-only; otherwise they can.

The easiest way to use both is the `wheel` command, which reads them itself:

```sh
printf '%s' 'build finished' | wheel msg planner --stdin
wheel read notes
```

A call with no wire for it exits 3. Calls that start more runs are limited:
call depth (default 4, `script_depth_exceeded`) and concurrent runs per project
(default 4, `script_concurrency_exceeded`).

## 6. WASM modules (M2)

> Not built yet.

Build a WASI preview 1 **command** module (`wasm32-wasip1`, entry `_start`).

| | |
|---|---|
| arguments | WASI argv: `argv[0]` is your language id, then `argv_before_file`, the file, `argv_after_file`, the caller's arguments |
| files | the run's directory is at `/work`; the file argument is `/work/<main_file>`. Do not write to it |
| environment | not part of the v1 contract; do not rely on any |
| board access | `wheel.call` |
| limits | 256 MiB of memory (operator-configurable); CPU bounded by the script's time limit (`timeout_secs`, default 60, at most 300) |
| exit | your `proc_exit` code; a trap is a failed run with one line on stderr |

The module is compiled from your `.wasm` on every run; keep it small.

### 6.1 `wheel.call` (v1 ABI, M2)

A host import is the module's only way to the board. The runner makes the
request with the run's token; the module never sees the token. It reaches only
`/v1/cli/*`, under the Script node's wires.

```
import  "wheel" "call"  (req_ptr, req_len, resp_ptr_out, resp_len_out) -> i32
export  wheel_alloc     (len) -> ptr

request: {"method": "POST", "path": "/v1/cli/msg",
          "body": {"to": "planner", "body": "hello"}}
```

**Your module must export `wheel_alloc`.** During `call`, the runner holds the
whole response, asks `wheel_alloc` for that many bytes, writes the response body
there. It then writes that address to `*resp_ptr_out` and the length to
`*resp_len_out`; both are zero when there is no response.

| Result | Meaning |
|---|---|
| 100 and above | the HTTP status |
| `-1` | refused before sending: bad method or path, request too large, or call depth |
| `-3` | runner error |
| `-4` | the response is over 1 MiB. The call is **not** re-sent, and may have taken effect |

A response is never truncated.

**The request.** It has only `method` (`GET` or `POST`), `path` and `body`;
there are no headers, and the runner adds the token. Before the first `?`, the
path may hold only letters, digits, `/`, `_` and `-`, has no empty segment, and
starts with `/v1/cli/`. `#` is refused anywhere. The query may hold
percent-encoded values (`/v1/cli/read?addr=notes%2Frow`) but no control
characters, spaces or non-ASCII, so encode those.

Do not call `wheel.call` from inside `wheel_alloc`; it is refused (`-1`).

**Size.** A request over 1 MiB is refused before sending (`-1`). Each route
keeps its own limit: a message body 256 KiB, a ctx value or table row 1 MiB.
Chest blobs over 1 MiB cannot go through `wheel.call` in v1, in either
direction; move them with `wheel write <chest>/<path> --file <file>` and
`wheel read <chest>/<path> --out <file>` outside the module, which use the chest
routes.

A pointer or length outside your module's memory traps the module.

## 7. What an extension can and cannot reach (M2)

> Not built yet.

Your extension is trusted code. The limits below protect the project from its
**agents**, which are not trusted:

- an agent reads secrets only through the vault wires of its own node;
- an agent cannot change an extension's files.

A **provider** starts the way any agent does: its node's own token and therefore
its node's wires, vault values wired to that node, and none of the engine's
secrets. It receives the
prompts and conversation of every agent that uses it.
Treat those agents' text as untrusted input.

Where secrets live, and what keeps other agents from them:

| Process | Its secrets | Kept from other agents by |
|---|---|---|
| Your provider | its environment and its agent's private directory | **only the project boundary** for now |
| Your native interpreter | the run's token file | **only the project boundary** for now |
| The WASM runner, for your module | the run's token, in memory | a root-owned, execute-only runner; without that, **only the project boundary** |

The boundary today is the project, not the node: every agent in a project runs
as the same user, so one can read what another's process holds, including its
credential directory and environment. Per-node separation is planned (task 26).
Do not copy an agent's credentials anywhere else, and do not write them to
files other than the agent's private directory.

A **language** runs source in a Script node, and scripts are **trusted**: Wheel
does not contain a run. Its board token is limited to the Script node's wires,
as for any node, but the process is not otherwise sandboxed. **A script can
read the project's secrets, and so can any agent allowed to write scripts**
(`may_write_scripts`).

**A limit you will hit:** an installed provider never receives a Claude
subscription login (`CLAUDE_OAUTH_SESSION`, `CLAUDE_CODE_OAUTH_TOKEN`, or any
value shaped like one), even from a vault wired to the agent. Use an API key.

## 8. When something is refused (M2 and M3)

> Not built yet. Only the codes shown in `code` are fixed by the plan.

| What you see | Cause | What to do |
|---|---|---|
| Manifest refused, unknown field | A misspelled or unsupported field | Compare with section 2 |
| Refused, "needs a newer engine" | A non-empty `codecs`, `dialers` or `listeners`, or a `probe` | Remove it |
| `script_depth_exceeded`, `script_concurrency_exceeded` | Too many nested or simultaneous runs | Flatten the call chain, or wait for runs to finish |
| Refused, reserved or already claimed name | A variable name, provider id or language id is taken | Choose another |
| Fetch stores nothing | A hash or size differs from the manifest or from `--sha256` | Re-hash the exact bytes you serve |
| Unpack refused | Links, device files, unsafe paths, setuid bits, duplicates or caps (section 3) | Rebuild the archive |
| Skipped at engine start | Missing or changed files, or a store that an agent or the daemon can write | Reinstall; fix ownership (4.3). The engine info and the board give the reason |
| `409` on `rm` | Still enabled somewhere | Disable it |
| `409 provider_unavailable` | The agent's provider is disabled or failed to load | Enable it, or read the load reason |
| `400 unknown_provider` | No such provider on this engine | Check the id and that it is enabled |
| `409 language_unavailable` | A stored Script node's language is not loaded | Enable the extension |
| `400 unknown_language` | Creating a Script node with a language the engine lacks | Check the id and that it is enabled |
| `502 spawn_failed` | The program did not start | Check `runtime`, `entrypoint`, `platform` |
| Exit 3 | No wire, or not allowed | Wire the node, or use an operator token |
| Exit 4 | Not found | Check the name |

## 9. Codecs, dialers, listeners (M4, M5)

> Not built yet, and the formats are not defined. Do not put these keys in a
> manifest.

Codecs will be WASM modules (M4). Dialers and listeners will be
separate processes speaking to the engine (M5). Both start only when a real use
needs them.

## 10. Examples

- [`examples/extensions/greet-cli`](../examples/extensions/greet-cli/): a
  language as an interpreter CLI, run by `node`.
- [`examples/extensions/greet-wasm`](../examples/extensions/greet-wasm/): the
  same language as a WASM module.
