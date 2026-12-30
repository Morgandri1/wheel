# Engine uid split (finding 070)

Status: plan rev 7 (code starts only after adversary clears it; PM). Folds adversary 946bdde2 (U1–U6) dbde65e8 (V1, the manifest, squatting, recycling, seccomp tests) aae8c202 (as_node AN1–AN6) 43c9f9a9 (S1 socket placement, V1 toolchain/git detail) and PM b90c5f45 (per-node scratch, disk cost and caps). approved by PM including per-node uids in the same batch. Adversary's 54f1999e review (U1–U6) is folded in. Owner: sdk (integration). Top priority for sdk-runtime and api.

## Problem

On every backend the engine and every agent, script and MCP child run as one uid. The engine's state
(`wheel.db` and its `-wal`/`-shm`, script run dirs) is writable by that uid, and every wire check reads
that state. An agent that writes the database directly can give itself any wire, including a vault
read, and the engine then decrypts the secret for it. Wire enforcement, task 31 inject and
`may_write_scripts` all rest on agents being unable to edit engine state.

## Goal

The engine runs as a uid that no child ever runs as. Each node that spawns children runs them under its
own uid (see "Per-node uids" below); the nodes share one project agent group.

Every entry of `<data>` that exists today is mapped. Anything not in this table is quarantined by the
migration (U1e), and a test enumerates a real data dir against it.

| Path | Owner : group | Mode |
|---|---|---|
| `<data>` (`/data/projects/<P>`) | engine : engine | 0711 |
| `wheel.db` | engine : engine | 0600 (`-wal`/`-shm`/`-journal` likewise, under umask 077; the db stays directly in `<data>`, which is 0711 and writable by the engine only) |
| `engine-tmp/` (the engine's own `TMPDIR`, set by the host; replaces `<data>/tmp` for the engine, since `tmp/` is now agent-group 1730 and B1 forbids the engine reading under it) | engine : engine | 0700, created by the host's root step |
| `builder/` (replaces `creds/builder`) | engine : engine | 0700 |
| `builder/wheel-token` | engine : engine | 0600 |
| `builder-run/` (replaces `run/builder`) | system uid `base + 63` : its own gid | 0700, created by the host's root step at each project start |
| `builder-run/<uuid>` (one Builder turn: HOME, CLAUDE_CONFIG_DIR, `system.md`) | system uid `base + 63` : its own gid `base + 63` | 0700 |
| `oauth-refresh/` | vault-credential uid `base + 62` : its own gid | 0700, created by the host's root step at each project start |
| `fetch-run/` (per mirror fetch: the askpass token file) | fetch uid `base + 61` : its own gid | 0700, created by the host's root step at each project start |
| `oauth-refresh/<uuid>` (one vault OAuth renewal: the CLI's config dir) | vault-credential uid `base + 62` : its own gid `base + 62` | 0700 |
| `chest/` | engine : engine | 0700 |
| `scripts/` | engine : engine | 0711 (traverse only, so a script node's uid reaches its run dir but cannot list or write) |
| `scripts/<id>/` (per script node) | engine : engine | 0711 (traverse only: sibling node uids cannot list run uuids) |
| `scripts/<id>/<run uuid>/` run dirs and files | engine : engine | run dirs 0711, files 0644, set explicitly; never writable by any node uid (S3 review L3: a sibling that knows a run path still cannot list the run dir) |

Residual (Low, adversary): script source and run files are readable by other node uids that know the
path (the agent group shares `base + 1`, and the path can show in a live `/proc/<pid>/cmdline` without
`hidepid`). Script source is user-visible board config, not a secret store: never put secrets in source.
Nothing under `scripts/` is writable by any node uid, which is the property the gate relies on. The
trusted-script gate (7afce48c `script_gate`) expects `scripts/` 0711 engine-owned under the split (not
0700), with its no-group/world-write checks unchanged; S3 adjusts it.
| `creds/`, `run/`, `oauth-staging/`, `tmp/` (per-node scratch) | engine : agent group | 1730 (sticky, group may create, nobody lists) |
| `creds/<node>`, `run/<node>`, `oauth-staging/<node>`, `tmp/<node>` | node uid : agent group | 0700 |
| `ws/`, `repos/` | engine : agent group | 1730 (sticky) |
| `ws/<workspace>` used by ONE node (the default), `repos/<node>` (that node's own git object store and common git dir: config, hooks)| node uid : agent group | 0700 (V1: private) |
| `sock/` | engine : agent group | 0750, not setgid (`cli.sock` 0666 inside; access is bounded by this dir and the peer-uid check) |
| `mirror/` (the git mirror, borrowed read-only through git alternates; `hooks/` empty) | fetch uid `base + 61` : its own gid `base + 61` | `mirror/` itself 0711 (no listing); each mirror's dirs 0755 and files 0644 (read-only to nodes); the dir itself created by the host's root step |
| `/tmp/wheel-scratch` (the root of every project's scratch) | root : root | 0711, created by the host as root at boot |
| scratch root `S = /tmp/wheel-scratch/<P>`, where `<P>` is the project's base uid `WHEEL_UID_BASE` (short, for the `sockaddr_un` budget of sockets under it; a block is never given to another project) (off `/data`, on the container's large ephemeral disk) | engine : agent group | 1730 (sticky), created by the host as root at each project start |
| `S/<node>/` holding `cargo/` (`CARGO_HOME`: that node's own registry and git caches), `target/` (`CARGO_TARGET_DIR`) and `tmp/` (`TMPDIR`) | node uid : agent group | 0700 (V1: private) |
| `ws/<workspace>` the operator configured on SEVERAL nodes | first user's uid : that workspace's gid `g_ws` | 2770 (setgid; only the sharing nodes hold `g_ws`) |

Toolchains: `RUSTUP_HOME` and the cargo/rustc proxies stay in the image's root-owned, read-only
locations (`/opt/rust`), never under a node-writable `CARGO_HOME/bin`. Git: each node's clone keeps its
own config, hooks and refs, and the objects it creates itself. It borrows every other object read-only from
the fetcher-owned `mirror/` through `objects/info/alternates`, which is mandatory: objects are never
copied per node. Each node's new objects go into its own `repos/<node>`. The mirror (adversary D1, D4):
- It is written only by the fetch uid `base + 61`: not the engine uid (which holds the database and
  keys), never a node uid, never root.
- **Which URL (sdk ruling).** The mirror set is the distinct `git.url` values of agent `workspaces` in the
  board DB. Those are written only through user routes (Session/ApiToken board writes); no node-token route
  can change an agent's `workspaces`, and if one is ever added it must refuse `git.url`/`vault_ref` changes
  (gate test). Each URL is canonicalised and must be `https://`, with no userinfo, query or fragment, and pass
  the §3d SSRF policy, else that workspace refuses with `workspace_url_refused`. One mirror per canonical
  (URL, credential) at `mirror/<first 32 hex of HMAC-SHA256(mirror salt, canonical url + "\n" + credential id)>/`,
  where credential id is `vault:<vault node id>/<key>` for a `vault_ref` or `anon` without one, so a node never
  borrows objects fetched with a credential it was not given;
  a `vault_ref` counts as given only while that agent holds a `read` wire to that vault at fetch time; a
  `vault_ref` naming a vault the agent is not wired to refuses that workspace (`workspace_vault_unwired`, test)
  rather than borrowing another node's credentialed mirror; where the mirror salt is 32 random bytes
  the engine creates once in `engine-tmp/` (0600). Since `mirror/` is 0711, a node finds only the mirrors its own
  gitdir's `objects/info/alternates` names, so a node with no workspace on a private repo cannot read its objects
  (S3 review note; residual: the path can show in a live fetch's `/proc/<pid>/cmdline` without `hidepid`). The `vault_ref` token is offered by askpass only
  for that URL's host. Nothing a node can write (its repo's `remote.*`, its files, its env) is ever read to
  pick a URL.
  Conditions (adversary U1–U3): U1 the fetch pins DNS, `-c http.curloptResolve=<host>:443:<the IP the
  policy approved>` and `-c http.followRedirects=false`, so neither git's resolver nor a redirect picks
  the connected address (gate: a host answering a public IP then 127.0.0.1 still connects to the public
  IP). U2 one canonical string, computed once, is used for the policy check, the mirror key, the askpass
  host match and the git argv; case, trailing dot, IDN/punycode, default `:443` and trailing slash all map
  to one key (test), and askpass refuses a host different from that URL's. U3 board apply previews show a
  `git.url` (and `vault_ref`) change explicitly, not only "workspaces replaced" (api `apply.rs`, web renders).
- Its `hooks/` is empty and its config is fetcher-owned. It fetches only from a fixed remote URL (below),
  never from a URL a node supplies, with `env_clear`, no global or system git config
  (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`), `HOME` set to an empty fetcher-owned dir,
  `protocol.allow=never` with `protocol.https.allow=always`, and no credential in the URL. The two
  `protocol.*` settings are passed as `-c` on the git command line (fixed constants, no secret), never
  through env. `GIT_TERMINAL_PROMPT=0` is set, so a 401 fails the fetch instead of waiting for input,
  and `-c credential.helper=` (empty) is passed so git never caches the token. The askpass helper
  receives only the token file's path (not secret), never the token.
- A private remote (D4 follow-up): the token comes from the vault the workspace config names. The engine
  writes it with as_node `write` as the fetch uid to `fetch-run/<uuid>/token` (0600). `GIT_ASKPASS`
  points at a fixed root-owned helper in the image that prints that file. The run dir is removed with
  `remove_tree` when the fetch ends, whatever the outcome. The token is never in the URL, the env or argv.
  The fetch uid holds it only for the length of one fetch.
- It is never pruned: an object referenced only by a node's clone would vanish.
- No group-writable git config or hooks exist anywhere.
Crates (PM 4d21a58b, superseding the earlier shared-store ruling): each node keeps its OWN cargo registry
and git caches in `S/<node>/cargo` (`CARGO_HOME`), which is private (0700) and off `/data`. A node writes
only its own cache, so no node can poison another's. A shared read-only crate store is NOT built in 070;
it is an optional later optimisation. Its precondition is adversary's D1–D3 and Q1: written only by the
fetcher uid `base + 61`, never run as `base`, crates.io sources only, and if cargo is used, run on copies
of `Cargo.toml`/`Cargo.lock` in a fresh directory with a root-owned `CARGO_HOME` config.
Adversary reviewed the no-cargo design (`__fetch-crates`: crates.io over https, checked against the lock
checksum, regular files only) and prefers it. Its conditions C1–C5 are preconditions for that later work:
- C1: the store is created by the fetch uid at boot (host root step) and lstat-verified before every
  fetch and every node spawn;
- C2: staging is a fetch-uid-owned dir on the same filesystem, so publishing is an atomic rename;
- C3: unpack limits apply to bytes actually written, plus an entry-count cap, with every entry under
  `<name>-<version>/` and modes set by the fetcher;
- C4: names are normalised as cargo does, and on a collision the first verified copy wins;
- C5: per-node rate limits and logged evictions;
- and its gate tests.
Today's per-PROJECT shared `S/cargo-target` goes away: a target dir that one node writes and another
executes (build scripts, test binaries) is a cross-node poisoning channel. Each node gets its own
`S/<node>/target/`. The old shared
`.cargo/` is DELETED in place, never copied or reused, because it may already be poisoned (adversary Q6:
a cross-filesystem copy of a poisoned tree, as root, could follow planted links). The delete is an
`unlinkat` walk that never follows a symlink and never crosses a device. It runs as the engine uid, which
owns these pre-split trees, never as root, and frees `/data`.

**`repos/` is never deleted (data loss).** Today every git workspace is a `git worktree` of a shared store
`repos/<name-hash>`, so local branches, unpushed commits, the stash and each worktree's HEAD/index live in
that store. Deleting it destroys them and leaves `ws/<…>/.git` dangling. Migration instead:
1. For each node with a git workspace, builds its private `repos/<key>` from the old store WITHOUT running
   git (the old repo config and hooks may be poisoned, and the engine uid holds the database): a no-follow,
   same-device copy, as the engine uid, of `objects/`, `refs/` (including `refs/stash`), `packed-refs`, and
   that worktree's own `worktrees/<wt>/` HEAD, index and logs. The old `config`, `hooks/`, `info/` and every
   other worktree's metadata are NOT copied. It writes a fresh minimal config (no hooks, the fixed
   credential-free origin URL, no alternates) and repoints `ws/<…>/.git` at it. The
   host's root step chowns it to the node uid through the manifest. Nothing is hard-linked (nlink > 1 is
   quarantined anyway). The copy rules (adversary M1–M6):
   - M1: from `worktrees/<wt>/` only `HEAD`, `index` and `logs/`; never `config.worktree` (it can set
     `core.hooksPath`/`core.fsmonitor`), and `gitdir`/`commondir` are written fresh, never copied.
   - M2: from `objects/` only loose objects and `pack/*.pack`/`*.idx`; never `objects/info/alternates` or
     `http-alternates`. Migration writes no alternates: `mirror/` does not exist yet (only the fetch uid
     creates it, on first fetch) and the copy is already complete. The engine writes a fresh alternates →
     `mirror/` at the first checkout after that mirror exists. And `*.keep`,
     `*.promisor`, `commit-graph` and `multi-pack-index` are skipped (regenerated).
   - M3: regular files and directories only; a symlink, FIFO, socket, device or nlink > 1 entry fails the
     node. Bytes are copied, never linked. Loose object names must match `[0-9a-f]{2}/[0-9a-f]{38}`; ref names
     must pass check-ref-format rules (no `..`, no leading `-`); a symbolic `HEAD` or ref must point under
     `refs/`, else it is reset to its target commit or the node fails.
   - M4: the root chown is per entry over exactly the manifest's paths, `fchownat(AT_SYMLINK_NOFOLLOW)` or
     `fchown` on an `O_NOFOLLOW` fd, refusing nlink > 1 (U1); never a recursive chown by path.
   - M5: each node's copy is capped in total bytes and file count (sized by the disk preflight); a cap hit is
     that node's failure (step 3).
   - M6: `ws/<…>/.git` must be a regular FILE (`gitdir: …`); it is rewritten, never followed. A `.git` that is
     a directory or a symlink fails the node.
   No `git fsck` as the node uid is needed: after the chown the copy holds only that node's data and git reads
   it under the fresh config.
2. Moves the old store whole, by rename, to `<data>/.quarantine-<ts>/repos/` (engine : engine 0700, no node
   uid can reach it), emits an event naming it, and keeps it until the operator removes it.
3. If any step fails for any node, the WHOLE migration refuses (`migration_workspace_failed`, naming every
   failing node and path), the engine exits non-zero, the host changes nothing, and the project stays on the
   pre-split layout until the operator fixes it. (The manifest cannot express a half-migrated node, so
   per-node refusal is not offered in this range.) To find this before a deploy restarts the board,
   `wheel-engine --migrate-uids --check` runs every copy rule read-only, writes nothing, and prints the
   same report; the release runs it against the live data dir before quiescing and aborts on a failure.
   U4 (adversary): "refuses whole" writes nothing. Copies go to a staging dir on the same filesystem that
   is removed on refusal, and nothing is renamed into place until every node has passed. The host backs off
   a project whose engine exits `migration_workspace_failed` (no restart loop redoing copies). `--check`
   uses the same fd-based, no-follow, depth-capped walk as the real run, and the real run re-checks
   everything instead of trusting a `--check` result.
Accepted residual: refs and objects that other nodes created before the split are copied into each node's
private store, exactly as pre-split `ws/` contents carry over unchanged. The split separates nodes from now
on; it does not retroactively separate what was shared before it.
Gate test: a worktree with an unpushed commit on a local branch, a modified tracked file, an untracked file
and a stash migrates. As the node uid afterwards, `git log --all`, `git status --porcelain` and
`git stash list` are identical to before, `.git` resolves inside `repos/<key>`, no old hook or config
setting survives (no `config.worktree`, no copied `objects/info/alternates`), and the old store is under
`.quarantine-<ts>/` and unreadable by every node uid. Plus one failing case per M3/M6 type (a symlinked
object, a FIFO, a bad ref name, a `.git` directory). The fetch uid fills `mirror/` with a fresh fetch from the configured origin. Per-node caches start empty and refill on the next fetch or build (a one-time
cost). Old shared entries in `S` (such as `cargo-target`, and loose files) are removed at migration, and
`S` is recreated with the modes above. Workspace paths (`ws/<workspace>`) do not change, so resume keeps working. A shared `CARGO_HOME` or object store would let one node plant a `config.toml` runner or a
rewritten object that another node then executes as itself.

### Disk cost and cleanup (PM: `/data` has hit ENOSPC repeatedly)

Measured on wheel-dev on 2026-12-30: `/data` is 4.6 GiB with 1.5 GiB free; the scratch disk (the
container's own disk, where `S` already holds today's build targets) has about 2 TiB free.
`.cargo/registry` on `/data` is 624 MiB; `repos/` (the shared object store) is 50 MiB; a node's worktree
checkout is 12–14 MiB; `creds/` (harness transcripts) is 2.2 GiB. No workspace is shared between agents.

| Per node | Where | Cost | Policy |
|---|---|---|---|
| git: own gitdir (index, refs, config, hooks, own new objects) plus checkout; objects through `mirror/` alternates | `/data` | 2–5 MiB more than today's worktree (12–14 MiB checkout, unchanged) | kept |
| `CARGO_HOME` | `S/<node>/cargo` | about 0.6 GiB per node, on `S`, not on `/data` | kept; never trimmed for a running node |
| `CARGO_TARGET_DIR` | `S/<node>/target` | 2–6 GiB for a wheel workspace build | capped |
| `TMPDIR` | `S/<node>/tmp` | small | emptied at each park |

Caps. The defaults are per node 8 GiB of `S/<node>` and per project 48 GiB of `S`, both set by env (`WHEEL_SCRATCH_NODE_CAP_BYTES`,
`WHEEL_SCRATCH_PROJECT_CAP_BYTES`; host config only, passed through by the host when set). At
each park, and before each spawn, the engine measures `S/<node>` through as_node (a new `usage(run_as,
path)` op: a non-following byte total, capped at 10M entries and 30 s). Reaching either bound counts
as over the cap (Q3), so many small files cannot hide usage. Over the node cap, it removes
`S/<node>/target` (reproducible) and logs `scratch_trimmed`. Trimming `target/` and emptying `tmp/` at
park always go through as_node `remove_tree` as the node's own uid (unlinkat, no symlink following),
never as the engine or root (Q4). Over the project cap, it trims the
largest parked nodes' targets first, then refuses the spawn with `scratch_full`, naming both
numbers. It never deletes `cargo/` caches of a running node.

Expected `/data` change for wheel-dev (10 agents): plus 2–5 MiB per agent for its own gitdir; the
mirror (about 50 MiB); plus one private copy of the old store per git node (about 50 MiB each, ~500 MiB for
10) while the quarantined old store is kept; minus 624 MiB because `.cargo/` leaves `/data`. Net: roughly
flat until the operator removes the quarantined store and then repacks.

**Pre-migration free-space check.** Before quiescing, the host computes what the migration needs on
`/data`: the mirror (the current `repos/` size), plus one copy of the old store's `objects/` and refs per
node with a git workspace (the private copies above), plus 8 MiB per node, plus a 256 MiB margin. The old
`.cargo/` is deleted before the mirror is fetched, but the check does not count that space; the old
`repos/` is kept in quarantine and is not freed.
If `/data` is short, it refuses
with `migration_disk_low`, naming the bytes needed and free, and changes nothing. Gate test: on a data dir with less free space than needed, migration refuses with that
reason and leaves the tree untouched.

**The scratch root is shared across projects (adversary Q2).** `/tmp` is the container's 1777 `/tmp`,
shared by every project's engine in the process backend. Today `/tmp/wheel-scratch` belongs to whichever
project uid created it first (live: owned by this project's engine uid, mode 0755). One project's agent
could pre-create another project's `S/<P>`, or the root itself, and plant build output there. So:
- The host, as root at boot, creates `/tmp/wheel-scratch` as root:root 0711. At each project start it
  creates `S = /tmp/wheel-scratch/<P>` as that project's engine : agent group 1730,; `mirror/` as the fetch uid.
- Before every use, the engine `lstat`-verifies owner, mode and not-a-symlink at both levels (the root
  and `S`) and at `S/<node>`. Anything wrong refuses with `scratch_root_untrusted`, naming the path; it
  is never adopted.
- Migration moves today's `/tmp/wheel-scratch` aside to an unpredictable `mkdtemp`-style
  `/tmp/wheel-scratch.quarantine-XXXXXX` (root:root 0700), then recreates it. It runs at host boot
  BEFORE any project-uid process exists (pre-split the old root is project-owned and its owner could
  swap it in sticky `/tmp`). The host renames it first, then sets owner and mode with
  `fchown`/`fchmod` on an `O_NOFOLLOW | O_DIRECTORY` fd of the renamed dir, never by path. The new root
  is made with `mkdir`; on `EEXIST` it quarantines again or refuses, never adopts or chowns by path.
- Gate test: a root or an `S/<P>` pre-created by another uid is refused, and nothing is built in it.
- `S/<P>` stays engine : agent group 1730, like `creds/` and `tmp/`; the host never creates `S/<node>`
  (PM). A squatted `S/<node>` (owned by another uid, or a symlink) is never adopted. Because `S` is
  recreated on every deploy, a sibling could otherwise squat it before the node's first spawn and block
  it forever, so the engine (owner of `S/<P>`) renames the squatted entry aside to an unpredictable
  `S/<P>/.quarantine-<uuid>`, logs an event naming the squatting uid, and the node's own child then
  creates a fresh `S/<node>`. Only if that rename fails is the spawn refused with
  `scratch_root_untrusted` (adversary, availability). Gate tests: a sibling-made or symlinked
  `S/<node>` is quarantined with the event and replaced, never adopted, and the symlink target is
  untouched; as node A, `rename` and `unlink` of node B's entry in `S/<P>` (and in `creds/`, `run/`,
  `tmp/`) fail with EPERM, and so does A renaming its OWN entry onto B's name.
- If the platform allows a per-project private mount or a per-project directory outside `/tmp`, S2
  uses that instead; S0 reports which.

**`S` is ephemeral (PM).** `S` is the container overlay, so every engine or host redeploy wipes every
node's targets and cargo caches. The first build after a deploy is cold: about 20–40 minutes for a wheel
workspace, plus a registry download of about 0.6 GiB per node. Warm-up order after a deploy: nothing is
pre-built or pre-fetched; each node fetches and builds on demand. The git mirror lives on `/data` and
survives. Targets are never persisted back onto `/data`.

`/data` guard. Before a spawn, a clone or a workspace materialisation, the engine checks the free space
on `/data`. Below 256 MiB (`WHEEL_DATA_MIN_FREE_BYTES`, host config) it refuses with `data_disk_low`, naming the free bytes, instead of
failing with ENOSPC partway through a write. Nothing on `/data` is auto-deleted: `creds/` transcript
growth is reported in the UI as disk use per node, and its retention is a separate task (outside 070).

### The Builder (sdk-extensions' review of `builder.rs`)

Adversary B1, found by sdk-extensions. Today the Builder's token sits in `creds/builder` and its per-turn scratch in `run/builder/<uuid>`. Both
parents become agent-writable (1730) under the split, so an agent could pre-create `builder`, plant a
token, or swap a turn directory between creation and use. The Builder's state therefore moves to `builder/` (engine only, 0700), and its turns move to
`builder-run/`, which only the Builder's system uid can write (the host's root step creates it, owned by
that uid, 0700):
- The engine reads `builder/wheel-token` itself and passes the credential to the Builder child through
  SpawnSpec's env. It is never read back from a file under a shared parent, and that env is readable
  only by the system uid. `store_token` and `clear` write it directly with `O_NOFOLLOW|O_EXCL` to a temp file, then
  rename.
- The Builder CLI runs as the dedicated system uid `base + 63`: never allocated to a node, and inside
  the seccomp `set*uid` range. It never runs as the engine uid (which can read
  `wheel.db`) and never as a node uid.
- The engine creates `builder-run/<uuid>` inside it with as_node `mkdir` as the system uid, writes `system.md`
  with as_node `write` as the same uid, and removes the directory with as_node `remove_tree`. The path is
  visible in the child's argv, but only the system uid can open it.
- Borrowing an agent's credential (`from_agent`: `read_token`, `oauth_token_from_store`) reads
  `creds/<X>` with as_node `read(run_as = X, max_bytes)`. The result is untrusted (AN2): it is used for
  that one Builder turn on X's behalf and never stored. Before it enters the Builder's env it must pass a
  length cap (4 KiB) and the token charset (printable ASCII without whitespace, `=` or control bytes);
  anything else fails the turn with a named error rather than passing arbitrary content (adversary B3).
- as_node takes `run_as`: a node slot, or one of the three system uids (fetch, vault credentials,
  Builder).
- The spawn path builds every `setgroups` list itself, since seccomp cannot inspect the list: `[]` for
  each system uid, and `[base + 1]` plus the node's own `g_ws` gids for each node (adversary B2).
- Migration: the old Builder token is NOT carried over (adversary): before the split any agent could
  have replaced its content with its own account's token, and the checks prove only the file's form.
  The whole `creds/builder` entry goes to quarantine (moved with `renameat` from a dirfd, no follow,
  with no live processes, per U1), an event "re-store the Builder credential" is logged, and the
  Builder reports needs-auth until the operator stores a fresh token. `run/builder` is wiped. Both old paths are on the U1 allowlist with
  these mappings.
- Each reserved system uid has exactly ONE purpose and is never reused for another job: the fetcher reads
  hostile input, refresh holds a vault refresh token, and the Builder holds the operator's credential. On a
  shared uid, a compromised one could read another's `/proc/<pid>/environ`. A new system job gets a new
  reserved uid, which lowers the node cap.
- The system uids `base + 61` (git mirror fetch), `base + 62` (vault credentials: OAuth refresh and vault-bound login, below) and `base + 63` (Builder) are excluded from
  slot allocation, from slot recycling and from the migration manifest, and cli.sock refuses them by
  name. They stay inside the seccomp `set*uid` range only so the engine can drop to them. Node cap: 59
  (slots 0..58). Gate test: cli.sock refuses peers with uid `base + 61`, `base + 62` and `base + 63`, and
  allocating all 59 slots never yields any of them.
- **Vault OAuth refresh (sdk-core's S1 review).** `refresh.rs` runs the harness CLI with a vault's refresh
  token in its env. That child must not share a uid with any node (which could read `/proc/<pid>/environ`)
  or with the Builder (an LLM turn). It runs as the dedicated refresh uid `base + 62`, in
  `oauth-refresh/<uuid>`, which the engine creates with as_node `mkdir` as that uid and removes with
  `remove_tree`. The engine does not create it first. What the CLI writes back is read with as_node `read`
  as `base + 62`, validated, then stored in the vault by the engine. It is untrusted until validated (AN2).
- **Login captured into a vault (`save_to_vault`; sdk-core's S1 review).** Today the login CLI runs as the
  node in `oauth-staging/<node>`, and the engine copies the result into a vault. A node's own agent could
  plant another account's tokens there and have them shared. When `save_to_vault` is set, the login CLI
  therefore runs as the vault-credential uid `base + 62`, in `oauth-refresh/<uuid>`, exactly like refresh.
  Both are engine-driven runs of the harness CLI and never an LLM turn, so they share one purpose: writing
  a vault credential. A login WITHOUT `save_to_vault` still runs as the node, and its result stays in
  that node's own `creds/<node>`. Gate test: a token planted in `oauth-staging/<X>` by node X's agent
  never reaches a vault.
- A `save_to_vault` login's begin and complete routes accept only an interactive Session (api). An
  ApiToken or node token gets 403, so an agent holding a user's API token cannot write its own account
  into a shared vault (adversary, E1 class). Gate test: an ApiToken gets 403 on both routes.
- Gate test: with `creds/builder` and `run/builder` pre-created by an agent, the Builder neither reads
  nor writes them, and migration quarantines them. A Builder child reports uid `base + 63` and cannot open `wheel.db`.

**Boot order (sdk-core's S1 review).** The engine canonicalises `WHEEL_DATA_DIR` at boot (as_node
refuses any symlinked component), then creates only the engine:engine dirs (`chest/`, `scripts/`,
`builder/`) with the modes above, BEFORE spawning any child. Every other parent is created by the
host's root step at each project start, because the engine is not in the agent group and has no
`CAP_CHOWN`, so it cannot create a group-owned or other-uid directory: the agent-group parents
(`creds/`, `run/`, `oauth-staging/`, `tmp/`, `ws/`, `repos/`, `sock/`), `engine-tmp/`, the system-uid
dirs (`builder-run/`, `oauth-refresh/`, `fetch-run/`, `mirror/`), `/tmp/wheel-scratch` and `S`. The
host passes `S` (= `/tmp/wheel-scratch/<base uid>`) to the engine as `WHEEL_SCRATCH_DIR`. The engine treats it as
untrusted input: it must equal exactly `/tmp/wheel-scratch/<its own WHEEL_UID_BASE>` (else boot refuses with
`scratch_root_untrusted`), and then passes the owner/mode check like every other entry; the path alone is
never trusted (adversary). The engine
verifies all of them with `lstat` (wheel-kernel `layout::verify_chain`). A parent that exists with the wrong
owner or mode refuses boot. Without this order, the first child to need a parent would own it.

**General rule (adversary B1).** No path the engine consumes may sit under a 1730 parent unless the
path's owner created it at node creation and the engine checks that owner before every read (AN6 and
AN2). Anything else the engine reads lives under an engine-only directory. Gate test: the boot check
lists every engine-consumed path and asserts this rule.

The host-level `host.db`, `master.key`, `sandbox-kind` and `update/` are outside every project's
`<data>`, are root-owned, and are unchanged.

There is no agent-writable ancestor of anything the engine owns, and no agent-writable ancestor of a
script run dir.

## Mechanism

1. **Uids.** Each project already owns a block of `UID_STRIDE` (64) uids from `base`. The engine runs as
   `base`. The agent group is gid `base + 1`. Node `n`'s slot gives uid `base + 2 + slot`. A shared
   workspace `k` gets gid `g_ws = base + 2 + k` from the same block, with `k < 59` so that `g_ws` stays
   below `base + 61`. gids and uids are separate id spaces; only the sharing nodes hold it. The system
   uids `base + 61` to `base + 63` each run with their OWN gid (the same number) and no supplementary groups
   (`setgroups([])`). They are not in the agent group, so they cannot create anything in a 1730 parent or
   a shared workspace (adversary, B1 follow-up). The host
   passes `WHEEL_UID_BASE` and `WHEEL_UID_STRIDE` to the engine. The engine refuses to start if they are
   inconsistent with its own uid. It also refuses if they are missing, unless `WHEEL_ISOLATION=shared_uid`
   is set explicitly, which only single-uid wheeld does. A host that forgets the block therefore fails
   closed.
2. **Privilege to drop.** The engine keeps exactly `CAP_SETUID` and `CAP_SETGID`, ambient across exec,
   and nothing else (contract §2). The host sets them with `PR_SET_KEEPCAPS`, its own uid drop, then
   capset plus `PR_CAP_AMBIENT_RAISE`. `no_new_privs` stays on.
   - Because `CAP_SETUID` is unrestricted, the host also installs a **seccomp filter** before exec:
     - `set*uid` (all variants, -1 allowed where the call permits it) is allowed only for `base` and
       `[base + 2, base + 64)`;
     - `set*gid` is allowed only for `base`, `base + 1` and the system gids `base + 61` to `base + 63`;
     - `setgroups` is allowed only with a size of at most 60. BPF cannot read the gid array behind
       the pointer, so the CONTENT of the list (`[]` for system uids; `[base + 1]` plus the node's own
       `g_ws` for nodes, all in `[base + 1, base + 61)`) is enforced by the single spawn path, and
       verified after the drop by reading `/proc/self/status` `Groups:` in the child before exec (api's Q1).
       This is NOT a kernel control: a compromised engine could `setgroups` to ANY gid, including another
       project's agent group or `g_ws`, or a system group, and reach those group-shared dirs. Its uid
       stays inside the block; its groups do not. G1 below closes this;
     - anything else returns EPERM.
   - **G1, groups outside the block (adversary). Decided (PM): option 3 ships in this task as a named
     residual; option 1 is the tracked follow-up, adopted if the S0 boot self-probe reports a root-made
     per-project user namespace available.** This range ships NO auto-enable path for option 1 (an
     untested-on-prod path must not switch on during the batched restart); option 1 is its own later
     range, built and reviewed after the prod probe result is read. Healthz and the host log state the
     residual. The boot probe only ever uses a RESERVED uid block at the top of the 31-bit range and
     refuses one in use; it never touches a live project's block. The block is excluded from allocation
     structurally (adversary P1): config validation refuses a `UID_RANGE_END` that reaches it, and the
     allocator never hands it out, whatever the config says. Gate test: a config with `UID_RANGE_END` up to
     `i32::MAX` refuses at host boot. The options, in order of strength:
     1. The host starts each engine inside a per-project user namespace whose `uid_map` and `gid_map`
        contain only that project's block. The kernel then refuses any id outside it, groups included.
        The engine stays unable to create a user namespace (U2a). S0 probes whether the platform allows
        a root-created user namespace.
     2. Otherwise, a root dropper per project: a minimal root-owned helper that the host starts, which
        performs every setuid/setgid/setgroups for that project's children and validates the request
        against the block. The engine then holds NO `CAP_SETUID`/`CAP_SETGID`. NOT planned (PM): it is
        put to Morgan only if S0's user-namespace line fails (a long-lived root process per project).
     3. Otherwise, a named Medium residual accepted by PM (adversary accepts it for this task, since
        it needs an engine compromise first): "a compromised engine can join any group, including
        other projects' agent and shared-workspace groups and system groups, and reach their
        group-permitted files; containment against that rests on the engine not being compromised."
        In PM's words: after an engine compromise, the engine can set arbitrary supplementary groups,
        which gives cross-tenant group access. It applies only once the engine itself is compromised.
        Production has one tenant today; it is still a real gap. Concretely, a compromised engine A can
        join project B's agent group and B's `g_ws` gids and reach B's group-permitted dirs: create in
        B's 1730 `creds/`, `run/`, `tmp/`, `ws/`, `repos/`; read B's 0750 `sock/`; read and write B's
        2770 shared workspaces. B's `<data>` is 0711, so it is traversable. (Making `<data>` 0710
        engine : agent group would only add a step, since A can add that gid too; not relied on.)
     Gate test for 1 or 2: from the engine, `setgroups([<another project's base + 1>])` fails.
     Residual-tracking test for 3 (adversary): under option 3 the same call SUCCEEDS, and the test
     asserts that, so adopting option 1 flips it and the residual cannot silently outlive the follow-up.
     - **U2a, user namespaces:** with `CAP_SETUID` in the parent namespace, a `uid_map` write can map any
       uid, and seccomp cannot filter that write. So `clone`, `unshare` and `setns` carrying
       `CLONE_NEWUSER` are denied, and `clone3` returns ENOSYS (its flags sit in memory and can't be
       inspected). This does not depend on the platform's unprivileged-userns setting.
     - **U2b, architecture:** the filter checks `seccomp_data.arch` and kills i386, x32 and
       `__X32_SYSCALL_BIT` calls. uid arguments are compared on their low 32 bits, with -1 as
       `0xffffffff`.
     - **U2c, credentials over sockets:** `CAP_SETUID` lets the engine send `SCM_CREDENTIALS` with any
       uid. No host-side component authenticates by `SCM_CREDENTIALS`; the host's peer checks use
       `SO_PEERCRED`, which the kernel fills in. This stays a rule, with a test that greps for it.
   - The engine cannot become root or another tenant even with a bug. The filter is inherited by every
     child.
   - Fallback, used only if S0 says seccomp is unavailable on Railway: a root helper per project, reached
     over a socketpair, that only ever spawns into the block. That would be a Morgan-level decision, as
     PM ruled. S0 must actually load the filter on Railway and show these failing: `setuid(0)`, `setuid(base+1)`,
     `unshare(CLONE_NEWUSER)`, `clone3`, and a 32-bit `setuid`. If Railway runs under gVisor, S0 also
     checks that it honours ambient caps and seccomp.
3. **The single drop point.**
   - `wheel_kernel::spawn::child_command(program, run_as)` is already the only way a child is built, and
     a test enforces that. It takes the target node's uid, and there is no default.
   - Its `pre_exec` drop:
     1. `setgroups([base + 1, <g_ws of each shared workspace this node is configured on>])`;
     2. `setresgid(g, g, g)`, then `setresuid(u, u, u)` (all three ids, so there is no saved way back to
        `base`);
     3. verify `getresuid` and `getresgid` are all the node's ids;
     4. clear the permitted, effective, inheritable and ambient cap sets explicitly, because a
        nonzero→nonzero setuid does not clear them. The bounding set stays, since the engine has no
        `CAP_SETPCAP`; with `no_new_privs` that is harmless;
     5. umask 007.
   - Gate (U3): a child's `/proc/self/status` shows CapPrm, CapEff, CapInh and CapAmb all 0, and
     `setuid(base)`, `setuid(<a sibling node's uid>)` and `setuid(<a uid outside the block>)` from the child all fail. From the engine, a sibling slot succeeds (that's the design) and an out-of-block uid fails under the filter.
   - Without a uid block, which is valid only for single-uid wheeld, the drop is a no-op, and the engine
     reports `isolation: shared_uid` on `/v1/engine`.
4. **Creation without chown.**
   - The engine never chowns anything.
   - The host (root) creates `creds/` and `ws/` with the owners and modes above.
   - A node's own dir is created by a short child already dropped to that node's uid. If the dir exists
     with any other owner, the spawn is refused with a named reason (squatting is a refusal, never an
     adoption).
   - Script run dirs are written by the engine as itself.
5. **Scripts.**
   - A run executes under the script node's own uid.
   - Python runs with `-I`, and node runs without `NODE_PATH`.
   - `HOME` is an empty, engine-owned, 0555 per-run dir (U5; task 26 R3b), so nothing can be planted in
     it during a run. The run gets its own writable `TMPDIR` under `tmp/<script node>`. The cwd is the
     run dir.
   - Gate: a planted `$HOME/.node_modules/x` or `$HOME/.node_libraries/x` is not loaded.
   - This is task 26's d54d896 rule, landing here.
6. **How children reach the engine.** Today a child's `wheel` and mcp-serve reach the engine over the
   control socket, which admits only the engine's own uid and root (`peercred.rs`). After the split
   that would shut every node out. So the engine listens on a second, CLI-only socket
   `sock/cli.sock`. It serves only `/v1/cli/*`, and its `SO_PEERCRED` admission accepts uids in
   `[base + 2, base + 61)`: node slots only. The system uids `base + 61` to `base + 63` hold no node token and are refused
   by the socket.
   - **Placement (S1).** `sock/` is engine : agent group 0750, which is NOT group-writable, so no node
     can bind an impostor there while the engine is down. `cli.sock` inside it is 0666: the engine
     is not in the agent group and `sock/` is not setgid, so a 0660 socket would carry group `base` and no
     node could connect. Who can reach it is decided by `sock/` (0750, agent group only, verified at boot by
     the layout check, which refuses boot on any other owner or mode) and by the `SO_PEERCRED` admission
     below. The engine unlinks, binds, then `lstat`-verifies the socket's owner and mode.
   - **The client verifies the server.** `wheel` and mcp-serve check the server's `SO_PEERCRED` uid
     equals `WHEEL_UID_BASE` and otherwise refuse with a named error. Gate: an impostor socket is
     refused.
   - Every CLI request must carry a node token whose node's slot uid EQUALS the peer uid. A token read
     from another node is therefore useless, which also closes the token-theft route around
     `may_write_scripts`.
   - The control socket keeps admitting only the engine's uid and root.
   - Docker mode keeps HTTP, so the token is the only identity there. Docker is not the production
     backend; this is stated in PROTOCOL.md.
7. **Acting as a node (`wheel_kernel::as_node`).** The engine cannot read, write or signal anything a
   node uid owns: kill(2) needs a matching uid or `CAP_KILL`, and `CAP_KILL` is never granted because it
   reaches other tenants. So every such operation goes through one kernel helper. It runs a short child
   via `child_command(<engine binary>, run_as)` with a hidden subcommand, and the binaries dispatch it to
   `wheel_kernel::as_node::serve`. The operations are:
   - `signal_group(pgid, sig)` and `signal_group_blocking` (for Drop paths);
   - `signal_all(sig)` = `kill(-1, sig)` as the node uid. It catches processes that left the group with
     `setsid`, and is used on delete, slot retire and before recycle (AN3);
   - `list(dir) -> [{name, kind, mtime}]`, non-recursive, capped at 10k entries;
   - `usage(path) -> bytes`, a non-following total (no device crossing), capped at 10M entries and 30 s;
     hitting a bound returns `OverBound`, which callers treat as over any cap;
   - `find(dir, name, max_depth <= 2) -> [{path, mtime, size}]`: regular files named exactly `name`,
     not following symlinks or crossing devices, capped at 10k entries. sdk-harness uses it to locate
     `creds/<X>/projects/*/<session>.jsonl`;
   - `read(path, max_bytes) -> bytes`, `O_NOFOLLOW` on every component. A file over `max_bytes` is an
     error, not a truncation; the ceiling is 64 MiB;
   - `tail(path, max_bytes) -> bytes`: the last `max_bytes` (at most 1 MiB), starting after the first
     newline in that window, so the caller only sees whole lines; a file that fits in `max_bytes` is
     returned whole, first line included. Cost and usage parsing reads the last
     line of the transcript this way; the result is untrusted (AN2, finding 071);
   - `write(path, mode, bytes)`, with the content on stdin and `O_NOFOLLOW|O_EXCL` to a temp file, then a
     rename;
   - `mkdir(path, mode)`;
   - `remove_tree(path)`;
   - `stat(path)`.

   Conditions on the helper (adversary AN1–AN5):
   - **AN1, no secrets in it.** `__as-node` dispatches FIRST in `main()`, before any config, env,
     tracing-to-file, sqlite or socket code. It refuses to run if any `WHEEL_*` secret variable is
     present. argv carries only the op and the path; content always travels on stdin. Gate: the
     helper's `/proc/self/environ` and cmdline hold no secret, and it opens nothing outside the op's
     path.
   - **AN2, results are untrusted.** Node X's own agents can ptrace the helper or swap the files it
     reads, so everything it returns is treated like harness stdout (F008): size-capped, strictly
     parsed, and able to influence ONLY node X's own state. Nothing read from a NODE-writable path is ever
     written into a vault, another node's files or shared engine state. Results read as a system uid
     from its own engine-parented dir (refresh, vault login) may be, after strict validation. `refresh.rs` and the auth probe are
     read-only consumers; in particular a child's `.credentials.json` is never synced back into a shared
     credential vault.
   - **AN4, the walk.** Every path op walks with `openat` and `O_NOFOLLOW` and never crosses devices.
     `remove_tree` relies on std's symlink-safe `remove_dir_all` (≥ 1.58.1, pinned by the toolchain) or
     an equivalent openat walk.
   - **AN5, the cwd.** If the cwd is missing or not a directory, the spawn is refused with a named
     reason. There is never a fallback cwd.

   This is also adversary's U4: every engine read or write inside a node-owned tree (OAuth refresh,
   auth status, prompt and MCP files, token files, workspace clone and materialise) goes through this
   helper or through `openat` on an engine-held fd. Never as an engine path walk, and never "fixed" by
   DAC override or chown.

   Every failure is returned as an error and NEVER read as "absent". An unreadable credential refuses the
   spawn; it does not pass a gate (sdk-harness audit item 4). `kill_on_drop` is not used for node
   children. Every stop, interrupt, park, budget stop, timeout and shutdown path calls `signal_group`
   through the helper and then waits. A grandchild that calls `setsid` leaves the group, so under the
   split each of those paths then calls `signal_all` (kill(-1)) as the node's own uid, which reaches
   exactly that node's processes. Never in `shared_uid` mode, where it would hit the engine; there the
   setsid escape is a documented residual. Gate test: with split uids, stopping, parking or
   interrupting an agent whose tool started a setsid'd, SIGTERM-ignoring, double-forked grandchild
   leaves no process of that node's uid.
8. **The working directory.** Rust std calls `chdir` before `pre_exec` closures run, so a cwd in a 0700
   node-owned workspace fails. `child_command(program, run_as)` therefore takes the cwd itself and
   `chdir`s inside the closure, after `setuid`. `Command::current_dir` is not used for node children; the
   existing guard test is extended to enforce that.
9. **Paths stay where they are.** `creds/<node>`, `run/<node>` and `ws/` keep their current paths.
   Claude keys transcripts by cwd, and codex may index session files by absolute path, so moving them
   would break resume. Only ownership changes.
10. **Content instead of shared files.** The engine never reads back a file it wrote for a child.
    `SpawnSpec` carries the prompt and MCP server contents for ACP drivers. The files the CLI child
    reads are written into `run/<node>` through `as_node::write`. This covers the token, prompt.txt,
    mcp.json, askpass.sh, codex auth.json/config.toml and claude `.credentials.json`/`.claude.json`.
    The engine's own copy of the token is its database row.

11. **Migration (existing projects).** Before the split everything under `<data>` is one uid, so
    ownership cannot tell an agent's plant from engine state (U1). On the first start after the upgrade:
    1. **Quiesce (U1a).** The host confirms through `/proc`, not just the project status, that no process
       runs as the project's uid. Otherwise it refuses with a named reason.
    2. **Slots.** The host starts the engine once with `--migrate-uids`. The engine checkpoints the
       database (`PRAGMA wal_checkpoint(TRUNCATE)`), allocates slots for existing nodes, writes a 0600
       manifest `{path → uid}`, and exits.
       Root treats the manifest as attacker-influenced (its inputs come from a database agents could
       forge before the split):
       - it is read only while no process of ANY uid in the block is alive (`/proc`);
       - it is opened `O_NOFOLLOW` and must be a regular file with `nlink == 1`, under a size cap, and
         parsed with a strict schema;
       - every target uid is in `[base + 2, base + 61)`, the node → uid mapping is injective (node slots only; the system uids are never manifest targets), and every
         per-node path (`creds/<X>`, `run/<X>`, `tmp/<X>`, `repos/<X>`, `S/<X>`, private `ws/`) maps to
         node X's own uid;
       - a manifest that breaks any rule refuses the migration, changes nothing, and is reported.
    3. **Allowlist (U1e/f).** The host checks each top-level entry against the layout table. Unknown
       entries move to `<data>/.quarantine-<ts>` (engine : engine, 0700) and are logged. `scripts/` is
       wiped and recreated. `wheel.db-wal` and `-shm` are removed after the checkpoint, never chowned.
    4. **Agent trees (U1b/c).** Each manifest path must lie under `creds/`, `run/`, `oauth-staging/`,
       `tmp/`, `ws/`, `repos/` or `S/`. The host walks it with
       `openat(O_NOFOLLOW|O_DIRECTORY)` and `fchownat(AT_SYMLINK_NOFOLLOW)`, and never descends through a
       symlink. Any regular file with `st_nlink > 1` is moved to quarantine, not chowned, because it may be
       a hardlink to engine state.
    5. **Engine files last (U1d).** After the agent-tree pass, the host `lstat`s `wheel.db` and the vault
       material and requires each to be a regular file with `nlink == 1`. It then `fchown`s and `fchmod`s
       them to `base` and 0600 through an fd, sets the dir modes, and re-verifies everything. Any mismatch
       refuses the start.
       **A hard-linked `wheel.db` is replaced, not refused (adversary ruling).** `--migrate-uids` (engine uid,
       engine otherwise stopped, block quiet), when `wheel.db` has nlink > 1: C1 `VACUUM INTO
       '<data>/wheel.db.migrate-<uuid>'` (sqlite itself, so the WAL is checkpointed; never a byte copy; the
       target is created fresh, nothing pre-created); C2 unlink `wheel.db-wal`/`-shm`/`-journal` by name before
       the swap (a sidecar with nlink > 1 is quarantined the same way); C3 fstat the new file (regular, nlink 1,
       engine-owned, 0600), `PRAGMA integrity_check`, fsync, `renameat` over `wheel.db`, fsync `<data>`, and an
       event naming the old link's path and inode; C4 the host's check above and every start's check then see
       nlink 1; C5 the old inode is left alone (it becomes a stale copy owned by whichever node holds its name).
       A planted hard link to any OTHER engine file (vault material) still quarantines and refuses; the
       Builder token is recreated fresh.
    6. The host starts the engine normally.

    7. **Rotation advisory (U1e).** Before the split every agent could read every other agent's
       credentials and forge wires. The engine rotates every node token at migration. The operator is
       told, on `/v1/engine` and in the host log, to re-issue the OAuth/API credentials held in creds dirs
       and to rotate vault values.

    The step is idempotent and logged. Any failure refuses the start with a named reason and leaves the
    tree as it was. The rollback floor (task 31 D1) covers downgrade: an older binary would run children
    as `base` again. The floor's feature probe gains `uid-split`, and a rollback below it needs the
    logged override.

## Backends

- **Process (prod, first).** As above.
- **Docker.** The container starts as root with `cap_drop: ALL` and `cap_add: [SETUID, SETGID, SETPCAP,
  CHOWN, DAC_OVERRIDE, FOWNER]` (api H7, adversary D2): the root entry step (`wheel-host engine-entry`: hard-link
  refusal, scratch reset, migration, layout, recycle) needs CHOWN/DAC_OVERRIDE/FOWNER to create node-owned dirs
  and traverse 0700 node trees on the volume, and SETPCAP because `PR_CAPBSET_DROP` returns EPERM without it.
  The image's engine role runs `wheel-host engine-entry` when started as root (`docker/entrypoint.sh`,
  adversary D1); it never drops to the engine uid itself first. Before exec, the entry trims the bounding set to SETUID/SETGID, stacks the
  block filter under Docker's default profile, keeps no-new-privileges, and execs the engine as `base`; no
  root and no other capability survive the exec, so the engine holds exactly what the process backend's
  does. Gate test: the engine's `/proc/self/status` CapBnd/CapEff/CapAmb show only SETUID/SETGID.
  Its seccomp profile is Docker's DEFAULT profile plus the set*id argument rules, not a replacement;
  the default already blocks `CLONE_NEWUSER` without `CAP_SYS_ADMIN`. It runs with
  `--security-opt no-new-privileges`, and the entrypoint drop gets the same tests as the process
  backend (U6). The entrypoint drops to `base` with ambient caps. The `docker.rs` note
  says to add the grant back in the same commit as the setuid calls, which this is.
- **wheeld (single uid, no root).** It cannot split, so it stays `isolation: shared_uid`, documented.
  Trusted script mode (PM, accepting 7afce48c as it is; supersedes a67230ac/71bef8cf and the W1–W5
  exception) refuses on every engine, hosted or wheeld, while any agent uid can write the database, the
  scripts dir or an interpreter path. It therefore refuses on `shared_uid`. It does NOT flip on by itself:
  it starts working once the split lands together with the S3 gate changes, T1 (the gate tests every
  non-engine uid of the block, not `geteuid()`, which is the engine after the split), T2, T3 and `script_gate`
  expecting `scripts/` 0711 instead of 0700 (adversary).

## Gate tests (adversary 070 conditions 1–4 are acceptance)

- Fail closed: the engine spawn env built by the host, in both the process and docker backends,
  never contains `WHEEL_ISOLATION`. Only wheeld sets it. Without a uid block and without that
  variable, the engine refuses to start.
- Disk: node A's build cannot write `S/<B>/target`. Over the node cap, a parked node's `target/` is
  trimmed and `cargo/` is kept. Over the project cap, a spawn refuses with `scratch_full`. With
  `/data` free below the guard, a spawn refuses with `data_disk_low` and writes nothing.
- With the engine running as `base` and an agent child spawned, the child can't open `wheel.db*`
  for write, can't create files in `scripts/` or any run dir, and can't create anything in an
  ancestor of either. Each is checked with real syscalls from the child.
- A forged-wire test: an agent-uid process attempts an sqlite write of a wire row. It must fail with
  EACCES, and `secret_get` stays refused. The test is `#[ignore]` until this lands, then mandatory.
- Every spawn site still goes through `child_command` (the existing guard test), and a spawned child
  reports its own node's uid (`base + 2 + slot`), gid `base + 1` and `CapEff == 0`; two agents get different uids, and neither can open the other's `/proc/<pid>/environ`, token file or `creds/<node>`.
- The seccomp filter, from the engine, refuses `setuid(0)`, `setuid(base + 1)`, `setuid(base + 64)`,
  `setuid(<another project's base>)`, a `setgid` outside `{base, base + 1, base + 61, base + 62, base + 63}`,
  and a `setgroups` larger than 60. A child whose `Groups:` line differs from its
  expected list refuses to exec. It allows `setuid(base + 2)` as the control. A node child (no caps)
  cannot `setuid` to a sibling slot.
- End to end under the split (adversary M1): a Builder turn, a vault OAuth refresh, a `save_to_vault`
  login and a mirror fetch each actually run and complete. Each system uid creates its
  per-run dir inside its host-created parent, and nothing fails with EACCES.
- System children: a Builder, vault-credential or fetch child reports its own uid and gid (`base + 61`
  to `base + 63`), an empty `Groups:` line and `CapEff == 0`, and gets EACCES creating anything in
  `creds/`, `run/`, `tmp/`, `oauth-staging/` or a shared workspace. An agent child's `setgid(base + 63)`
  (and to any system gid) fails. A borrowed token over the cap or outside the charset fails the Builder
  turn.
- V1: agent A cannot create, modify or read anything in agent B's private workspace, `repos/<B>`,
  `S/<B>` or `tmp/<B>`. A third node not configured on a shared workspace cannot enter it.
- Script runs: a planted `usercustomize.py` or `.pth`, `~/.node_modules/x` or ancestor
  `node_modules/x` is not loaded.
- Migration: a pre-split data dir starts, is converted, and the board, agents and workspaces still
  work.
- The `uids_prove_isolation` gate is rewritten. "Child uid ≠ engine uid" now proves engine isolation
  only. The rewritten gate (adversary G2) requires the script's uid to be unique among ALL node uids
  (agents, other scripts, MCP and tool children), not the engine uid, and outside the system range
  `base + 61 .. base + 63`, computed from the uids the drop actually produced and the isolation mode
  on `/v1/engine`, never from config or env. Test: two script nodes forced onto one slot (fixture)
  make `=1` refuse.
  Under the split it passes and `WHEEL_SCRIPT_EXEC=1` (isolated) runs; on a single-uid wheeld
  (`isolation: shared_uid`) the gate fails and `=1` still refuses. "Trusted" requires the uid split
  plus the checks above on every engine (no wheeld exception). Gate test: `=1` runs under the split, refuses on shared_uid.

## Acceptance criteria 5–8 (PM, from adversary's run-verified 070 follow-up)

5. The engine runs with umask 077. `wheel.db`, `-wal` and `-shm` are explicitly 0600. Their directory is
   `<data>` itself, 0711 engine-owned: nobody else can list it or create in it (so no planted `-wal`, `-shm`
   or hard link), and the 0600 files cannot be opened. The db is not moved into a 0700 subdirectory, which
   would change the migration and the host layout for no gain. Script run dirs and files are given their 0755/0644 modes explicitly, never via umask. The
   engine refuses to start, with a named reason, if the project dir, the db or `scripts_dir` is owned by
   or writable by any agent uid or the agent group. This is checked at boot and in CI. (sdk-runtime; api creates the dirs
   with the right owners.)
6. No symlink is followed when the engine writes into an agent-owned dir (creds dirs, token files,
   workspaces, script-run inputs). Use `openat` with `O_NOFOLLOW` from a held directory fd, or write from
   a child already dropped to the agent uid. (sdk-runtime; sdk-harness for harness-written files.)
7. `fs.protected_hardlinks=1` is checked at engine start; the engine refuses to start without it.
   (sdk-runtime)
8. The engine stays non-dumpable, and its control socket stays 0600 and engine-owned.
   `WHEEL_ENGINE_SECRET` and the vault key never appear in an agent's env or in any agent-readable
   file. (sdk-runtime; api for the socket path and env handed over at spawn)

QA test: as an agent uid, `INSERT` into `node_tokens` and into `wires` fails with EACCES/EPERM, and no
forged token or wire resolves.

## Per-node uids (phase 2, same release batch; PM ruling)

One shared agent uid would let agent A read agent B's `/proc/<pid>/environ` (injected vault values), token
file and credential dirs, and so use B's wires. Morgan's rule that agents read secrets only through their
own wires needs per-node uids. Workspaces are private by default (V1). Sharing one is an explicit operator
choice that merges the sharers' trust domains.

| Id | Who |
|---|---|
| `base` (uid and gid) | the engine |
| gid `base + 1` | the project's agent group; no process runs with uid `base + 1` |
| uid `base + 61` (system: fetch) | git mirror fetches: writes `mirror/` only; network, no secrets; never assigned to a node |
| uid `base + 62` (system: vault credentials) | the harness CLI for vault OAuth refresh and for `save_to_vault` logins; never an LLM turn; never assigned to a node |
| uid `base + 63` (system: Builder) | Builder turns; never assigned to a node |
| uid `base + 2 + slot`, gid `base + 1`, slot 0..58 | each node that spawns children: agents, and script nodes for their runs. MCP and tool children run as their agent's uid |

- **Slot allocation.** The engine keeps an engine-owned `node_slots (node_id, slot)` table and allocates
  the lowest free slot on a node's first spawn. When slots run out, the spawn is refused with
  `uid_slots_exhausted`, naming the cap. It never falls back to sharing.
- **Creation (squatting).** At node creation, BEFORE the id is visible on any route, the engine
  creates `creds/<node>`, `run/<node>`, `oauth-staging/<node>`, `tmp/<node>`, `repos/<node>`, `S/<node>` (with `cargo/`, `target/`, `tmp/`) and the node's
  private workspaces through a child dropped to that node's uid. Any later spawn that finds one of them
  not owned by the expected uid refuses with a named reason and never adopts it. A configured workspace
  path that already exists with an unexpected owner is refused, not cloned into.
- **Delete and slot reuse.** Deleting a node RETIRES its slot:
  1. `as_node::signal_all(SIGKILL)` as uid X, i.e. `kill(-1, SIGKILL)`. That kills every process of X without
     `CAP_KILL`, including backgrounded and `nohup` ones.
  2. Retired slots are recycled only by the host's root step at the next start of the project. Root
     verifies in `/proc` that no process of X exists. It removes the node's dirs, `lchown`s anything
     else under `<data>` still owned by X to `base` (no link following; `nlink > 1` → quarantine), and
     sweeps `/tmp`, `/var/tmp` and `/dev/shm` for X-owned entries (lstat, no follow) and SysV IPC
     objects owned by X. Then it marks the slot free through the manifest exchange.
  3. The same sweep runs for every uid of a block when the whole block goes to another project
     (cf. 069).

  A new node therefore never inherits an old node's files, processes or IPC. Retired slots count
  toward the cap until they are recycled.
- **Shared workspaces (V1) — DEFERRED out of this range (sdk ruling, S3).** Today every workspace is
  `ws/<agent name>/<path>`, so two agents with the same path already get separate trees; turning that into one
  2770 tree would silently merge existing agents into one trust domain. In this range every workspace stays
  private and nothing is refused. Shares come later behind an explicit opt-in flag on the workspace, built as
  described below. Until then the manifest's `shared_workspaces` is always empty and the `g_ws` rows of the
  layout table and the setgroups list do not apply.

  Later design: a workspace is private unless the operator opts the same path in on
  several agents. Then it gets its own gid `g_ws`, held only by those agents.
  - The UI and the docs state plainly that agents sharing a workspace share ONE trust domain for
    secrets: code one of them leaves there (git hooks, `build.rs`, Makefiles, `.cargo/config.toml`,
    `node_modules/.bin`) runs with the other's env and credentials.
  - Membership takes effect at spawn: the supplementary groups are fixed by the drop. When the operator
    removes a node from a share, or deletes the share, the engine parks every affected running node at
    once (stop now, resume on the next message), so no process keeps `g_ws` past the change. The park
    ends with `signal_all` as the node uid (AN3, `kill(-1)`), not only a process-group kill, so a
    `setsid`'d child cannot keep the group. Gate test: the node first spawns a `setsid`'d child; after
    removal, none of its processes hold `g_ws` and none can open the workspace.
  - git's `safe.directory` is set for exactly those paths in each sharing node's own git config,
    written via `as_node`.
  - Children get umask 007. Everything else a node writes sits under 0700 parents, so the umask only
    widens access inside a shared workspace.
- **Seccomp and `child_command`:** see Mechanism 2 and 3.
- **The script gate.** Runs now execute under the script node's own uid, so `uids_prove_isolation` can
  pass for real (child uid differs from the engine's and from every agent's). `WHEEL_SCRIPT_EXEC=1`
  (isolated) becomes meaningful, and the trusted vs isolated rulings still apply.
- **Single-uid wheeld.** It reports `isolation: shared_uid`. Trusted scripts refuse on shared_uid
  (agent uids can write the database and scripts), with no wheeld exception.

Estimate: plus about one day on top of the shared-uid work, in the same range.

## Ownership and order

| Step | Who | Paths |
|---|---|---|
| S0: a host BOOT SELF-PROBE (PM), reported on healthz and shipped in this range's deploy, never a command run by hand: seccomp load and the refusals above, ambient caps, a root-made per-project user namespace (uid_map/gid_map = a block), and a per-project private mount. Report-only; it uses a uid block no project uses and touches no project | api | none |
| S1 drop in `child_command(program, run_as)`; uid block in kernel config; `isolation` on `/v1/engine` | sdk-core (spawn.rs, config.rs), reviewed by sdk-runtime | crates/wheel-kernel |
| S2 host: engine as `base` with ambient SETUID/SETGID + seccomp (block-range filter); `creds/`/`ws/` creation; migration and slot-recycle root step (manifest validation, O_NOFOLLOW, lchown); docker cap_add + profile | api (named editor of `crates/wheel-engine/src/host/**` for this task), reviewed by sdk-runtime | crates/wheel-engine/src/host |
| S3 engine: boot refusal, file modes, `node_slots` allocation/retire, `--migrate-uids` manifest, per-node dir creation via child, script run layout (`-I`, HOME), gate tests, floor feature `uid-split`, `uids_prove_isolation` rewrite | sdk-runtime | crates/wheel-engine (not host/), crates/wheeld, std-extensions supervisor |
| S4 harness: verify claude/codex run with HOME/config under `creds/` as the node's own uid; nothing writes under engine paths | sdk-harness | std-extensions harness |
| Review | adversary (070 conditions), QA (gate tests + process-backend integration) | |
| Release | PM batches it with other engine/host changes (board restart) | |

Base: origin/main 257b727a. Branches: `sdk-core/uid-split-drop`, `api/uid-split-host`,
`sdk-runtime/uid-split-engine`, stacked in that order and integrated by sdk as one range.

Estimate: S0 half a day. S1 half a day. S2 and S3 1.5–2 days each, in parallel after S1. Review and
QA 1 day. About 3–4 working days to a reviewed range, plus about 1 day for per-node uids if ruled in.

Trusted script mode waits behind this on every engine. The rest of task 31 (inject) can still be reviewed
in parallel, but it means little until this lands.

## S3 review rulings (adversary, on sdk-runtime/uid-split-engine 7edede60)

- **E1 (High), planted stores.** Before the split no `repos/<uuid>` can exist legitimately (the node id is
  appended only under a split). Migration therefore quarantines every pre-existing `repos/<uuid>` whole, with
  the rest of the old store: it is never claimed, merged or chowned. The engine renames a staged copy into
  `repos/<key>` only if the target is absent (`RENAME_NOREPLACE`); never merges. The manifest lists
  `repos/<key>` only for stores this run created, and the host chowns only those, refusing a manifest
  entry whose path existed before the engine's run (it checks the staged inode the engine recorded). Gate
  test: a planted `repos/<victim>/hooks/*`, `config` or `objects/info/alternates` never reaches the victim's
  uid, and the victim's first fetch runs no planted hook.
- **E2, MCP transport.** The MCP config carries `WHEEL_ENGINE_URL` (the node's unix socket), and the CLI/MCP
  client refuses any non-unix engine target whenever `WHEEL_UID_BASE` is set (`engine_url_refused`). Both.
- **E3, script isolation before spawn.** A script run refuses BEFORE spawning when there is no uid block or
  no node uid; the post-spawn `/proc` and slot-table check stays as the second gate. `ScriptProgram` (the
  extension script path) goes through the same gate.
- **E4, script leftovers.** Runs of one script node are serialised (a per-script-node lock; other scripts run
  concurrently, and the project's concurrency cap counts them). Every run, including timeout and refusal,
  ends with the group kill then `signal_all` as the script's uid while holding that lock, so no leftover
  outlives its run or sees the next one.
- **E5, the R2 gate test.** QA's root job: a `setsid`'d, SIGTERM-ignoring, double-forking grandchild is gone
  after every stop path, checked in `/proc` by uid, with another node's processes surviving; and the
  replacement child after clear/restart/interrupt survives. Plus sdk-runtime's non-root ordering test.
- **L1** split with a TCP listen refuses at boot. **L2** a node whose provisioning fails does not start
  (no best-effort). **L4** scratch is measured per owner uid across all of `S`, and `S/.quarantine-*` is
  removed as its owner's uid at the next start. **L5** a failed `kill_left_behind` (other than ESRCH)
  leaves the agent in `error` with the reason, and delete kills before it retires the slot. **L6** the
  set-aside event names the squatting uid (done).
- Boot also checks the engine's own supplementary groups (exactly the expected set, cf. L9), and
  `/v1/engine` reports isolation as measured by those boot checks, not as configured.
- A sign-in in progress runs as the node uid: stop, delete, recycle and shutdown end it; self-exit, park,
  env-park, interrupt, clear and restart skip `signal_all` while a sign-in is active for that node (the
  harness's own group is still killed).
  Conditions (adversary S1): (a) an env-park after a NARROWING (a removed or changed value) never skips
  `signal_all`: it first ends any active sign-in for that node with a named reason (`sign_in_ended_by_narrowing`),
  then sweeps. (b) Only a user/operator route (`auth/begin`) starts a sign-in, never anything a node token
  reaches, and a sign-in has a hard lifetime of 10 minutes, after which it ends (`sign_in_expired`), so it
  cannot be held open to shield leftovers. (c) Test: start a sign-in, leave a `setsid`'d child of the node,
  narrow a key; after the env-park the child is gone and the sign-in has ended with that reason.
- **Mirror tokens (S3 C).** The mirror fetch uses only the workspace's `git.vault_ref`. A git workspace with no
  `vault_ref` is fetched anonymously (a public repo still works; a private one stops fetching after the split).
  `--migrate-uids --check` lists every git workspace without a `vault_ref` as INFO ("fetched anonymously"), never
  as a warning or failure: it cannot tell a private repo offline, and a public repo (such as the wheel-dev board's)
  needs nothing set. An operator with a private repo sets `vault_ref` on it. A node's own push/fetch with its vault token in env is unchanged.

## Integration rulings (sdk, after 3b22b954)

- **Alternates.** The engine records in its database every mirror key a node's store has borrowed from and
  regenerates `objects/info/alternates` whole from that record at each checkout. It never reads or appends
  to the existing file. Each line is `mirror/<32 hex>` naming an existing directory owned by the fetch uid;
  the file is opened `O_NOFOLLOW` and refused if `objects/info` or the file is a link. A credential change
  keeps the old key, so borrowed objects stay reachable. Test: a planted line is gone after the next
  checkout.
- **Object content.** The migration copy inflates and hashes every loose object (sha1 or sha256 per the
  repository format) and refuses the node on a mismatch, in process, never with git as the engine uid. At
  the first checkout, before alternates are written, `git index-pack --verify` runs on each copied pack as
  the node uid with `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null` and `core.hooksPath=/dev/null`; a
  failing pack is quarantined with a node event.
- **E1, host half.** After quiescing and before `--migrate-uids`, root snapshots every child of
  `<data>/repos` by (dev, ino). A store the manifest claims whose (dev, ino) is in the snapshot is
  quarantined whole. No manifest field is needed. The engine half is unchanged: never adopt an existing
  `repos/<key>`; build in staging and rename with `RENAME_NOREPLACE`, failing the node with
  `migration_workspace_failed` if the name exists.
- **Retired slots.** `uid-retired.json` (`{version, base, nodes: [{node, key, scratch_key, uid, paths}]}`)
  lists only `creds`, `run`, `oauth-staging` and `tmp` under `<key>`; uids are unique, and node/key may
  repeat. The host acts only on paths it derives from `key`, and refuses an entry naming anything else,
  keeping that slot retired. `ws/` and `repos/<key>` are handed to the engine and never deleted, so
  unpushed work survives an agent delete. The host answers with `uid-recycled.json`
  (`{version, base, recycled: [uid]}`). The engine drops a reused uid from the retired list before its new
  node starts.
- **Manifest.** There is no `retired` key (`deny_unknown_fields` refuses it), and a non-empty
  `shared_workspaces` is refused while shares are deferred.
- **Workspace validation.** `validate_workspace` refuses duplicate paths after normalisation, and hidden
  or control characters in path, url, ref and vault_ref. The mirror accepts only `https://host:443`.
  Narrowing validation itself to https only is a follow-up after 070.
- **WAL page size before the first open (RUSTSEC-2026-0459).** Before `--migrate-uids` first opens the
  pre-split `wheel.db`, the engine reads the `-wal` header's page size and compares it with the database
  header's. A `-wal` that differs or is malformed is quarantined (renamed aside, never opened) and named in
  the report; a clean shutdown leaves an honest `-wal` checkpointed, so it passes. This closes SQLite's
  uninitialised page-cache read on the migration's first open until the rusqlite 0.41 bump lands. The
  `deny.toml` ignore expires 2027-01-31 and is not extended without this check. Owner: sdk-runtime.
- **L1 scope (docker backend).** The docker backend runs a split engine with `WHEEL_LISTEN=tcp://0.0.0.0:7000`
  inside the container (the host reaches it over the docker network), so an unconditional L1 would stop every
  docker engine booting. L1 therefore refuses a TCP listen under a block **unless** the engine carries
  `WHEEL_ENGINE_ENTRY=docker`, a marker that only `wheel-host engine-entry` sets in its own exec environment
  after its root step (never taken from the container env). `WHEEL_ROLE=engine` is not the key: the process
  backend sets it too. The process backend's env allowlist never contains the marker (its exact-key-set test
  says so), and the docker proxy policy refuses it in a container create. Even under the exception only
  `tcp://0.0.0.0:7000` is accepted, and the container publishes no host port. Named residual, in this plan
  and on healthz: node children in the same container, and other projects' containers on the same docker
  network, can reach :7000; every route needs the engine bearer, which is only in the engine's environment
  (`/proc/<engine>/environ` is unreadable to node uids). If the docker backend ever serves more than local
  development, this exception goes (a unix socket in a host-mounted directory). The process backend
  (production) is unix-socket only, with L1 and no exception. Tests: under a block a process-style env with
  `tcp://` refuses boot; an engine-entry-marked env with `tcp://0.0.0.0:7000` boots; the marker in a container
  create is refused.
