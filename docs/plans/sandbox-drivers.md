# Plan: sandbox drivers (task 26)

**Status:** draft for adversary review. No driver code is written until adversary signs off on this plan.
**Owner:** sdk (plan, trait seam). Implementation goes to sdk-runtime, with api for host/infra.
**Inputs:** api's read-only capability probe of the production wheel-host (2026-12-29); sdk-runtime's driver research (at 1771102); the `Sandbox` trait
(`crates/wheel-engine/src/host/sandbox/mod.rs:45`); `docs/proposals/wheeld-docker-arm.md` (#141);
`docs/proposals/sandbox-escape-hardening.md`; redteam findings 007, 048, 060.

## 1. What production can actually do (measured, not assumed)

api took these readings from the live wheel-host on Railway. All of them were read-only: /proc, /sys and DNS lookups. One fact matters
more than the rest: **an agent's shell is a child of the production wheel-host**. Agents run in the process backend, so
anything an agent can see is the production host's view.

| Capability | Prod wheel-host | Consequence |
|---|---|---|
| Runtime | Podman-style, not privileged, AppArmor `containers-default` enforced | We get nothing beyond what the platform passes in |
| Bounding caps (root's ceiling) | Podman's default 11: CHOWN DAC_OVERRIDE FOWNER FSETID KILL SETGID SETUID SETPCAP NET_BIND_SERVICE SYS_CHROOT SETFCAP | No SYS_ADMIN, NET_ADMIN or SYS_PTRACE |
| `/dev/kvm`, `/dev/net/tun`, vhost-vsock, vhost-net | absent (the VM under the container has kvm_amd with nested=1, but Railway doesn't pass it through) | **No microVM drivers on Railway** (Firecracker, Cloud Hypervisor, Kata) |
| User namespaces | `unprivileged_userns_clone=0` and no SYS_ADMIN | **No gVisor on Railway**: rootless needs userns, root mode needs SYS_ADMIN, and ptrace mode needs SYS_PTRACE. Inferred; the definitive `runsc --rootless do true` check was not run, because it would mean putting a fetched binary on prod |
| Seccomp | mode 2 (platform filter); NNP=1 on our children | We can stack our own seccomp-bpf filter |
| Landlock | ABI 7 (version query only) | Available unprivileged: filesystem rules, TCP bind/connect rules, and signal/abstract-socket scoping |
| cgroup v2 | namespaced, with cpuset cpu io memory pids … delegated | A per-project cgroup may be possible. **Unconfirmed**: whether the host's cgroupfs is writable (a root-only check, to be run by Morgan or by the host at boot) |
| Railway service knobs | builder, dockerfile, start command, replicas, healthcheck, region, restart (`infra/railway/README.md:193`) | No privileged, device or capability setting exists to ask for |

Railway's settings expose nothing more, so its ceiling is **uid separation + Landlock + seccomp + cgroups (if writable) + rlimits**.
Stronger isolation (a VM or a user-space kernel) means **moving wheel-host to a KVM-capable host**. That is the same shape of move
as 048's planned migration. It is a cost and ownership decision for Morgan (§6), not a code task.

## 2. Is `Sandbox` the right seam? Yes, with four small changes

Today's trait covers project-level lifecycle: `provision/start/stop/restart/destroy/status/engine_base`. A VM, gVisor or hardened-process
driver still has exactly that lifecycle. Taking each concern from the task brief in turn:

| Concern | Today | VM / gVisor driver | Verdict |
|---|---|---|---|
| **Control channel** | `engine_base() -> String` (`mod.rs:56`). The proxy parses `unix://` (`proxy.rs:95`) and dials it itself (`:353`, `:471`); TCP goes through reqwest; process.rs has its own healthz dialler | Firecracker and Cloud Hypervisor expose guest vsock as a host unix socket that needs a `CONNECT <port>` preamble; QEMU uses `AF_VSOCK`. TCP over a tap would put the engine bearer on a network the host must then firewall, so prefer vsock | **Change 1:** the driver owns dialling. `fn endpoint(&self, id) -> EngineEndpoint { Tcp(Url), Unix(PathBuf) }` plus one `connect(&EngineEndpoint) -> byte stream` used by the proxy, the WS bridge and every healthz probe. A VM driver adds `VsockUds{path, port}` / `Vsock{cid, port}`, and the guest runs a small vsock→unix forwarder in front of the engine (which listens only on tcp/unix). Today there are three diallers; afterwards there is one, so a new transport is a compile error everywhere at once |
| **Data volume** | Driver-private (`/data/projects/<id>` 0700, `wheel-p-<id>-data`) | A sparse ext4 block image per project. Not virtio-fs/9p: Firecracker lacks virtio-fs, and a shared-fs host daemon is both extra attack surface and a risk to sqlite WAL. Destroy = delete the file; backup = stop (or freeze) and copy. It also gives a real disk quota | Fits. `provision`/`destroy` already own it; the host's disk-floor check (`mod.rs:405`) still applies |
| **rlimits / cgroups** | Driver-private (process: setrlimit after the drop, `process.rs:291`) | VMM vCPU/RAM caps plus a host cgroup around the VMM; rlimits don't cross the boundary and the guest sets its own pids limit. Each VMM runs under its own unprivileged uid from `store::allocate_uid` | Fits. Limits are a driver concern. The *values* come from one `ResourceLimits` struct in host config, shared by every driver, so a project's limits don't change when its driver does |
| **F007 per-node uid** | **Not built, and no longer a goal** (Morgan, 2026-12-29: "per-node isolation isn't the goal … Vaults are the only things that need true per-node isolation"). Only per-*project* uids exist (process driver); every child runs as its engine's uid (`api/script_routes.rs:128`, `docker.rs:307`) | The guest kernel owns in-guest uids, so the driver allocates none for them | Fits. What replaces F007 is **vault isolation** (§3 "Goal"), enforced in the engine's spawn path, so it holds identically under every driver |
| **Secrets delivery** | `Secrets` passed to `provision`/`start`; env for process (`process.rs:133`) and docker (`docker.rs:231`). Docker also **persists** it in the container config on disk | A one-shot push over vsock at boot to the engine by exec env or a pipe fd, with nothing left on tmpfs (§6.5 S2). Never the rootfs, the kernel cmdline, or Firecracker MMDS (any guest process, agents included, can read MMDS, so the vault key would be exposed). No memory snapshots written to disk | Fits. A rule every driver states and tests: **no secret on any argv or in any at-rest driver artifact** (VMM cmdline, runsc spec, container create body, disk image) |
| **Isolation reporting** | Missing. Nothing says what a driver actually enforced | — | **Change 2:** `fn isolation(&self) -> IsolationReport` lists the layers in force (`uid`, `landlock(abi)`, `seccomp`, `cgroup`, `gvisor`, `vm`). The host logs it at boot, bearer-gated host routes return the detail (the unauthenticated `/healthz` returns only `{ok, meets_minimum}`, R7), and boot **refuses** when the configured minimum isn't met. No silent downgrade (same rule as #141's "no fallback to embedded") |
| **Shutdown of all** | `EmbeddedSandbox` has its own `shutdown_all` | Docker and VM drivers may let tenants outlive the host | **Change 3:** add an optional `async fn shutdown_all(&self)` with a no-op default, as #141's M1 already proposes. One definition, not two |
| **Re-adoption** | Engines outlive a host restart. Docker lists its own containers (`list_project_containers`), but outside the trait | A VM driver has to re-adopt or kill its VMMs on boot | **Change 4:** `async fn list(&self) -> Vec<(Uuid, Status)>`, so reconcile-on-boot and orphan GC become generic. **Adversary D:** it identifies engines by host-held facts only: `host.db` rows, and for process mode a pidfd + `/proc/<pid>` uid == the project uid + exe == the engine binary path. **Never** a pid file or marker inside the tenant's data dir; otherwise a tenant can name another tenant's (or the host's) process and reconcile adopts or kills it. Conformance test: "a forged pid file in the data dir is ignored" |
| **Spec drift** | Docker hashes the full create spec, secrets included, and recreates on mismatch (`docker.rs:254`, `:375`) | Same requirement for kernel, rootfs and limits | A stated driver obligation, tested by the conformance suite (§5): restarting after a secret rotation must give the new secret |

None of the four changes forces a migration. Today's four implementations (docker, process, external, embedded) gain `endpoint`
by wrapping their current string and an `isolation()` that tells the truth. sdk-core reviews the type changes.

## 3. Drivers, and where each one runs

| Driver | Where | Status | Isolation between projects |
|---|---|---|---|
| `process` | **Railway prod**; wheeld natively | exists | uid per project + rlimits |
| `process` + **hardening layer** (this plan, H1–H4) | Railway prod | new | + Landlock + seccomp + per-project cgroup (if writable) |
| `docker` | self-hosted (VPS compose) | exists; arm in #141/#149/#163/#165 | container + proxy-gated daemon |
| `docker` + `runtime: runsc` or `kata` | self-hosted, where the daemon has the runtime registered | #141 M5 (measure first). **A runtime option on the docker driver, not a new driver.** runsc blocks host unix sockets unless `--host-uds` is set, which the unix engine channel needs. **Adversary H:** use `--host-uds=open` (connect only, never `all`), and mount only the engine's socket dir into the sandbox | + user-space kernel (gVisor) / guest kernel (Kata) |
| `firecracker` (opt-in, §6) | any host **with /dev/kvm**; Morgan's local box first | planned, FC0–FC4. Biggest costs: guest egress (tap + NAT + tenant firewall) and a kernel/rootfs build pipeline from `Dockerfile.host` | a separate guest kernel |
| `external`, `embedded` | dev; wheeld | exist | none / uid |

**The production critical path is the hardening layer.** It is the only stronger isolation Railway allows, and it is cheap.

### Hardening layer for `process` (implementation: sdk-runtime; review: adversary on every layer PR)

Adversary reviewed fa1d196 and approved the direction. R1–R8 below are that review's requirements. They are binding on H1–H4 code.

**Goal: vault isolation, not node containment (Morgan's ruling, 2026-12-29).** V1 plus the per-child layers (V2–V6) are **the vault boundary, permanently**. They are not an interim stand-in for per-node uids. Nodes may reach each other inside a project; wires
are the rules, and containment between nodes is not a goal. **Vaults are the exception: a vault value must be obtainable only
through a wire to that vault.** That is broken today. Every child runs as its engine's uid, so any agent can get every vault value,
including vaults it has no wire to, by these paths:

| # | Path to a vault value without a wire (P = path) | Closed by (V = adversary requirement, below) |
|---|---|---|
| P1 | read `/proc/<engine>/environ` → `WHEEL_VAULT_KEY`, then decrypt the ciphertext in `wheel.db` (or read `WHEEL_ENGINE_SECRET`, which bypasses every wire) | **V1** (engine non-dumpable) now; the V3 nested domain; and E1 below |
| P2 | open `wheel.db`, `-wal`, `-shm` (vault ciphertext; also any echoed value in transcripts) | V2 allowlist excludes `wheel.db*` |
| P3 | read a **sibling's** `/proc/<pid>/environ`: vault keys are exported into a wired agent's env at spawn | **V3**: each child gets **its own** nested layer, even with identical rules. Sibling domains are not ancestors of each other, so Landlock's ptrace hook refuses. This is why "one layer per child" is mandatory, not stylistic |
| P4 | read a sibling's token file and call `wheel secret get` **as** that sibling (a wire bypass through the engine) | V2: a child reads only its own token file and config dir. **So sibling tokens stay in scope**, because they are a vault path |
| P5 | read a sibling's credential files: `D/creds/<node>/` is its HOME and `CLAUDE_CONFIG_DIR`/`CODEX_HOME`, holding `.credentials.json`, `auth.json`, `wheel-token`, `.auth-<uuid>` temp files and harness transcripts (which can echo vault values). `CODEX_AUTH_JSON` delivery is **not built**; codex `auth.json` comes from API login today | V2: own `creds/<node>/` RW, own `run/<node>/` RO, nothing else under `creds/` or `run/` |
| P6 | make a sibling dump core and read the dump | `RLIMIT_CORE=0` for the engine (V1) and every child |
| P7 | plant code in a writable **workspace** shared with a vault-wired agent (git hooks, build scripts, package scripts); it then runs inside the holder's domain with its env | **Refused by default, residual only where the operator opts in** (PM, M1 final, 2026-12-29). The engine refuses to start an agent whose workspace overlaps an agent of a different **vault class** (§3, M1), naming both nodes, unless that workspace entry carries `share_across_vault_classes: true`; the UI shows a warning on every agent using such an entry (web, later). Implicit stores (tool caches, target dirs, the `D/repos/*` clone store) are never part of this residual: M1 enforces them |

**E1, defence in depth for P1:** the host stops passing `WHEEL_VAULT_KEY` and `WHEEL_ENGINE_SECRET` in the engine's environment.
It hands them over on an inherited pipe fd that the engine reads once and closes. `/proc/<pid>/environ` shows the exec-time environment,
so `unsetenv` would not remove them. Then a single Landlock bypass no longer yields the master key from environ (memory stays
behind the ptrace rule). **The secrets pipe is the one fd that crosses an exec without
`CLOEXEC`** (adversary): the engine reads it and closes it before anything else starts, and the V5 child-fd test runs with E1 in
place. Belt and braces: every child's `pre_exec` calls `close_range(3, ~0U, CLOSE_RANGE_CLOEXEC)`. That marks rather than closes,
so Rust's own exec-error pipe still works.

**Requirements (adversary's V1–V6, 2026-12-29; R2, R3, R5 and R6 from the earlier review stand; R1 becomes "per-node uid is out of scope"):**
- **V1 (PM calls it E0), now, in the engine itself:** `prctl(PR_SET_DUMPABLE, 0)` + `RLIMIT_CORE=0` at engine startup. It must be the engine calling
  it, not the host's `pre_exec`, because `execve` resets dumpability. Adversary run-verified that it blocks same-uid reads of
  `/proc/<engine>/environ` and `/proc/<engine>/fd`. Test: a same-uid child gets `EACCES` on `/proc/<engine>/environ` **and** `/proc/<engine>/fd/*` (the latter also closes the
  `wheel.db` fd route). It needs no Landlock and no ABI gate, so it ships **first**, in the next engine range.
  It can't protect children: their `execve` resets it too, which is why V3 exists.
- **V2:** a Landlock filesystem allowlist per child, excluding `wheel.db*`, secret material, `chest/`, `scripts/`, and other nodes'
  config dirs and token files.
- **V3:** one nested `landlock_restrict_self` layer per child, even with identical rules. Adversary run-verified on ABI 7 that it
  blocks sibling `/proc/<pid>/environ`. Named tests between siblings, each with a vault key exported into the target:
  - `/proc/<pid>/environ` read;
  - `process_vm_readv`;
  - `ptrace(PTRACE_ATTACH)`;
  - `pidfd_getfd`.
- **V4: every** spawn gets its own child domain, not just the agent-controllable ones. Engine-driven children carry secrets in
  their env too: OAuth refresh holds the refresh token, git holds `GITHUB_TOKEN`. At the shared uid any agent could read them
  through `/proc` unless they're in their own nested domain. Spawn inventory (sdk-runtime, at 62eca30; all built by
  `child_command`, wheel-kernel `spawn.rs:62`):
  harness (`supervisor/mod.rs:984`), script route (`api/script_routes.rs:196`), program adapter (`adapters/program.rs:188`),
  builder turn (`builder.rs:678`), OAuth login (kernel `oauth.rs:153`), OAuth refresh (kernel `oauth.rs:409`), git workspace
  clone (`supervisor/workspace.rs:101`) and git remote probe (`:137`). MCP servers and tool shells are grandchildren and inherit
  their agent's domain.
  - The one spawn function takes a **profile**: agent, script, program, builder, login/refresh, git (shared clone store + workspace).
    Each profile is an explicit allowlist. git and cargo do cross-dir renames, so the profiles that need them handle `LANDLOCK_ACCESS_FS_REFER`.
  - The scanner (R3b) covers wheel-engine, wheel-std-extensions and wheel-kernel.
  - **The scanner is not enough on its own:** going through the one function must also mean getting a **child** domain. A process
    left at the engine-domain level can read every sibling's environ, which defeats V3. So there is a behavioural test per profile:
    the spawned child tries to read a sibling's `/proc/<pid>/environ` and gets `EACCES`.
- **V5:** `CLOEXEC` on all of the engine's fds (R3d). Every fd at spawn time comes from std/tokio/SQLite (no raw libc or
  `from_raw_fd` in prod code), so it's `CLOEXEC` by inference. The in-child `/proc/self/fd` test proves it. Also: every spawn sets
  stdin explicitly. git (`workspace.rs:79`, `run_capped`) currently inherits the engine's fd 0; set it to null. The host sets
  explicit stdio on the engine.
- **V6:** `HardRequirement` everywhere (R3e), plus the zero-skip pinned-kernel CI gate (R6).

**Credential-bearing files under `D = /data/projects/<id>`** (sdk-runtime inventory at 62eca30, static read):
- *No child may reach:* `D/wheel.db*`; `D/creds/<other node>/`; `D/creds/builder/`; `D/run/<other node>/`; `D/oauth-staging/<id>/`
  (a live login store during sign-in); `D/run/builder/<uuid>/` (builder child only).
- *The child's own only:* `D/creds/<node>/` (read/write, because the harness refreshes credentials and writes transcripts) and `D/run/<node>/` (read-only).
- *Shared within a vault class (M1); across classes only by explicit operator opt-in:* `D/ws/**`, `TMPDIR`. The `D/repos/*` bare clone
  store and the tool caches are **per class** (M1), never shared across classes. A value lands here only if an agent that holds it writes it there. That's the agent disclosing what it was
  given, the same as messaging it to a sibling, not an engine leak. "Only through a wire" covers what the engine hands out, not what an
  agent chooses to share.
- *Ruled (adversary, 2026-12-29):* `D/.cargo/credentials.toml` and any auth a tool cache stores. **Closed by M1, no extra rule.**
  Only a vault-wired agent can hold a vault value, and under M1 it runs on its **own** `CARGO_HOME`/pnpm store (decided per spawn), so
  `cargo login` with a vault value writes into a store no sibling shares. A `credentials.toml` in the empty class's `CARGO_HOME` can only hold a
  token a non-vault agent was given some other way, which is that agent's own disclosure within its class. Option (a), allowlisting `CARGO_HOME`'s
  subdirs, is **not** adopted: cargo creates `.package-cache`, `.package-cache-mutate` and `.global-cache` at the `CARGO_HOME` root, so
  it would break builds for no vault gain.
- *Harmonised with V2:* `D/chest` and `D/scripts` are **excluded** from the child allowlist (agents reach chest through the engine,
  and a script child reads only its own script file). They are not shared stores, despite the inventory line above; read it as
  `D/ws/**` and `TMPDIR` within a vault class (across classes only with the P7 opt-in); `D/repos/*` and the tool caches per class.
- *Host level:* `/data/host.db*` holds every project's engine secret and vault key. It was found world-readable on prod (2026-12-29),
  and a hotfix is in flight separately from this plan.

**Loopback residual (adversary, vault-relevant).** A vault-wired agent running a loopback server that reflects its env or files (a dev
server, jupyter, an HTTP MCP) hands those values to any sibling. Loopback is shared and Landlock can't filter it. That is the holder's
own disclosure, but it is easy to do by accident, so it is stated here and in `isolation()`. Ingress is checked: `/ingress/*` is public
by design, and its endpoint bearer comparison is constant-time (`api/ingress.rs:343`), so a child reaching it directly gains nothing a
webhook caller lacks.

**Docker arm (accepted follow-up, not prod; PM, 2026-12-29).** V1 closes P1 for the process backend only. On the docker arm, tini
(agent uid, dumpable) holds the engine secret/vault key in its environ until E1 lands. A root tini is not the fix: with every
capability dropped it can't signal a non-root engine (no `CAP_KILL`), so clean shutdown would break.

**Known interim (adversary):** until H2's ABI-6 signal scoping lands, a same-uid child can still `kill` its engine. That is denial of
service only, not a vault path.

**Not goals** (Morgan's ruling): siblings reading each other's workspaces, chest/scripts dirs, `/proc` listings or cmdlines.
The H1 allowlist may still leave some of these out where that's free, but no test asserts it and no work is spent on it.

**Script execution gate (adversary's predicate; lifting it remains PM/Morgan's call).** Today `uids_prove_isolation(own, child)`
(`api/script_routes.rs`) refuses every script, because the child's uid always equals the engine's. With F007 dropped that check can
never pass. The gate existed because a script child could read sibling tokens and the engine's secrets, so its token didn't bound it
to its own wires. V1–V4 close exactly that, for scripts the same as for agents, which already run arbitrary code under the same conditions.
- A script in a workspace shared across vault classes (possible only through the P7 opt-in) counts as **unproven** (refused). That's
  the P7 residual applied to the gate.
- **Replacement predicate:** this spawned script child is in its own nested Landlock domain (`restrict_self` returned success in its
  `pre_exec`, under the script profile, which excludes `wheel.db*`, token and vault files, and other nodes' dirs) **and** the engine is
  non-dumpable (V1), **and** the script child cannot load code from a writable home (adversary R3b on task 30, which applies to
  today's built-in python/node as well as to extension languages):
  - its `HOME` is set by the runner to a fresh per-run directory outside every profile's write set except that run's own script
    child, never the shared project uid's passwd home (which the agent profile may write);
  - `PYTHONNOUSERSITE=1` is set, so no user site-packages or `usercustomize` load;
  - no writable `NODE_PATH`, and no `~/.node_modules` or `~/.node_libraries` reachable from that `HOME`;
  - the script's directory and every ancestor up to `/`, including `/data/projects/<id>` itself, are outside every profile's write
    set. node resolves `node_modules` and `package.json` `"type"` from every ancestor, and python3 puts the script's directory first
    on `sys.path` (task 30 R3a);
  - tests: a `usercustomize.py` and a `~/.node_modules/x` planted in the agent profile's writable home are not loaded by a python
    or node script run; a `node_modules/x` or an `x.py` planted in a writable ancestor of the script's directory is not loaded.

  It is reported per spawn.
- **Shape kept:** unproven ⇒ refuse. The existing fail-closed structure and its tests stay; only the predicate changes.
  `WHEEL_SCRIPT_EXEC` remains the operator switch.
- **Ingress-triggered scripts:** endpoint → script runs on public input, so the V4 scanner and the per-profile behavioural test cover
  the script spawn path explicitly.

**Where restrictions are applied (R3).** This applies to every layer.
- (a) `landlock_restrict_self` and seccomp restrict only the calling thread, and ABI 7 has no TSYNC. So **nothing self-restricts at runtime**.
  The **host** applies the engine's domain in the engine spawn's `pre_exec` (`process.rs:407`, after `drop_privileges`). The **engine**
  applies each child's nested domain in that child's `pre_exec`.
- (b) **One spawn function** in the engine. Reconcile-on-boot, restart, crash-restart, script exec, MCP children, workspace git clones and
  harness auth probes all go through it. A scanner test, in the route-scanner style, fails on any `Command::new` /
  `tokio::process::Command` in wheel-engine, wheel-std-extensions and **wheel-kernel** (home of the spawn helper `child_command`,
  `spawn.rs:63`) that bypasses it, unless the site is on an allowlist naming a reason.
- (c) **Async-signal safety.** The Landlock ruleset fd and the BPF program are built **before** fork. `pre_exec` only calls
  `prctl(NO_NEW_PRIVS)`, `landlock_restrict_self` and `seccomp(SET_MODE_FILTER)`. The ruleset fd is `CLOEXEC`.
- (d) **Inherited fds bypass Landlock.** The engine's sqlite, listener and token-file fds must be `O_CLOEXEC` before any spawn.
  A test lists `/proc/self/fd` from inside a child and expects only stdio and the harness pipes.
- (e) **No best-effort.** Every access right the configured minimum depends on is `CompatLevel::HardRequirement`. The rust crate's
  `BestEffort` default would silently drop rights the kernel lacks, and `isolation()` would then report something that isn't enforced.

**Truthful reporting (R7).** `isolation()` derives each layer from what the syscalls returned (the `restrict_self` return value,
`Seccomp: 2` in the child's `/proc/<pid>/status`), never from config. The unauthenticated `/healthz` returns only `{ok, meets_minimum}`.
Layer and ABI detail sit behind the host bearer, because the host becomes public under 048.
**Two reporters (sdk-runtime review):** the host can vouch only for what it applied to the engine (and V1 is applied by the engine
itself). The child layers (V2/V3) are applied by the engine, so the **engine** reports them, per spawn kind: agent, script, MCP, builder.
It reports them on its bearer-gated health/status route. The host's `isolation()` merges the two, and the minimum check requires
**both**: a host that has applied its part but runs an engine that can't apply child layers does not meet the minimum.

- **H1 Landlock filesystem: an explicit allowlist (R2).** Landlock can only allow. It can't subtract a subdirectory from an allowed
  parent, so every ruleset is written out as an allowlist.
  - *Engine domain:* the image's read-only paths (`/usr`, `/lib*`, `/etc`, `/opt`, `/bin`, the toolchains), read/write on
    `/data/projects/<id>`, its `/run/wheel/<id>` and its tmp dir.
  - *Child domain, nested under the engine's, always its own layer even when the rules are identical:*
    - read-only: the image paths;
    - read/write: its own config dir, its workspaces (shared only within its class unless opted in), its own tmp dir, and its class's build caches per M1 below;
    - **M1, vault classes (PM ruling, final, 2026-12-29).** A node's **vault class** is the exact set of vaults it is wired to,
      decided at each spawn. Nodes in one class hold the same secrets, so sharing within a class leaks nothing; agents with no vault
      wire form the empty class. Classes are **equal-set only, never subset**: sharing with a subset would hand the larger class's
      extra vaults to the smaller one.
      - **Toolchains read-only:** `RUSTUP_HOME` and any toolchain install dir (including task 23's per-project installs) are
        read-only to children; only the engine/host installs toolchains.
      - **Per-class caches:** `CARGO_HOME` (and its `bin` on `PATH`), `CARGO_TARGET_DIR`, the pnpm store, compiler caches (sccache)
        and every other build/cache/bin path the engine sets project-wide exist once per class. A node that changes class uses the
        new class's caches; **caches never move or get copied between classes**.
      - **Grants take effect at spawn:** a vault wire granted to a running agent serves nothing (no `secret get`, no env export)
        until the agent restarts into its new class. `secret get` requires **both** the vault set recorded at spawn **and** a current
        wire, so a grant waits for the respawn while a revoke takes effect at once. A grant to a running agent restarts it through the
        normal park/resume path.
      - **Clone store is an implicit cache:** the `D/repos/*` bare clone store (objects, git config and `hooks/`) is **one bare repo
        per class**, and the engine provisions a class's worktrees only from its own class's repo. The alternative, config and hooks
        read-only to children, is not taken: Landlock can't keep `config` read-only while the common dir stays writable (git
        replaces it by lockfile and rename), and commits must write refs and objects there. One class's git config or hooks (`core.hooksPath`, `core.fsmonitor`, `core.sshCommand`, filters,
        `credential.helper`) never run in another class's worktree.
      - **Workspaces:** overlap across classes is refused by default (see P7), with the per-entry opt-in
        `share_across_vault_classes: true`. The engine checks at agent config create/update, at vault-wire create and grant (409
        `workspace_spans_vault_classes`, naming the workspace and both agents), and again at spawn, since wires can change in between.
      - **Out of scope:** native-OAuth (harness login, non-vault) credentials. V2 already excludes other nodes' config dirs.
      - **Tests:** a `rustc-wrapper` planted in another class's `CARGO_HOME/config.toml` doesn't run in a vault-wired agent's
        `cargo build`; a planted bin shim doesn't run either; a child write under `RUSTUP_HOME` gets `EACCES`; a hook planted from
        class A doesn't run on a class-B commit (and neither does a `credential.helper`); a vault wire granted at runtime serves
        nothing before restart; a revoke while running refuses `secret get` at once; a cache planted by class {A} doesn't run in
        class {A, B}; two agents of one class share one cache; after a class change the old caches are untouched and unused; a
        cross-class workspace overlap is refused at config, grant and spawn without the opt-in and allowed with it;
    - read-only: **its own** run dir, `<data_dir>/run/<node>` (`prompt.txt`, token, `mcp.json`; `supervisor/mod.rs:946-964`,
      wheel-kernel `config.rs:240`). Without it no harness can start. Never another node's run dir;
    - a script child: read-only on **its own** script file, even though `scripts/` as a whole is excluded;
    - devices: `/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/tty` and `/dev/pts`. Not `/dev/fd`: a Landlock rule binds to the inode resolved when it is added, so `/dev/fd` would resolve to the engine's own `/proc/<pid>/fd`. A child reaches its own fds through the `/proc` rule below;
    - `/proc` read-only. Tools need `/proc/self`. Another process's `environ`/`mem` stays closed by V1 (engine) and V3 (siblings),
      because those are ptrace-mode checks, not filesystem rules;
    - `/tmp` read/write, for compatibility. Each child's `TMPDIR` points at its own tmp dir, so well-behaved tools stay private. Making
      the shared `/tmp` itself private is the later R4 work (out of vault scope).

    It does **not** include `wheel.db`, the vault or token files, other nodes' dirs, `chest/` or `scripts/`.
  - *Named, mutation-checked tests:*
    - a same-uid child cannot read `/proc/<engine pid>/environ`, cannot open `/proc/<engine>/mem` and cannot `pidfd_getfd` from it
      (Landlock's ptrace hook, ABI 1+);
    - a child cannot open `wheel.db` (or `-wal`/`-shm`), another node's token file or another node's config dir;
    - a child cannot read a **sibling's** `/proc/<pid>/environ` (V3), with a vault key exported into the sibling;
    - end to end: an agent with **no** wire to vault `v` cannot obtain any value of `v` by any of P1–P6;
    - test targets are made `0777`, so a pass proves Landlock blocked the access, not DAC (R6c).
> **PM scope ruling (2026-12-29):** vault isolation is V1–V6 above. Per-node uids, private workspaces, signal scoping and seccomp are
> **outside that scope**. H2's network and scoping items and H3 below are kept as written (R2/R4/R5 stand) but are later, separate
> hardening. They are not part of vault isolation and don't gate it.

- **H2 Landlock network and scoping (R2, R4).**
  - **Decision on TCP connect:** CONNECT_TCP is left **unhandled**. Landlock has no per-port deny, and allowing 65k ports is fragile.
    The host's `:7100` stays bearer-gated, and 048 removes the host from the shared network.
  - **BIND_TCP is handled** with a per-project port range, so one tenant can't squat a port another tenant's agent expects. Port `0`
    (ephemeral) is always allowed, because cargo and node tests bind `:0`. Fixed dev ports outside the range (3000, 5173, …) **will
    fail**. The R4 compatibility gate tests a dev server, and the agent preamble tells agents which range to use.
  - **Abstract unix-socket scoping (ABI 6) is kept.** Abstract sockets bypass DAC entirely today.
  - **Signal scoping (ABI 6):** its value is *same-uid within a project*, i.e. a node signalling its engine or a sibling.
    Cross-uid `kill` already fails without `CAP_KILL`; the fa1d196 claim about that was overstated.
  - **Residuals, stated here and in `isolation()`:**
    - Loopback TCP is shared across tenants, and Landlock can't filter by address. Tenant A's `127.0.0.1:3000` (a dev server,
      jupyter, an unauthenticated HTTP MCP) is reachable from tenant B. Only a network namespace closes this, and Railway gives us none.
    - `/tmp` and `/dev/shm` are shared mounts. Without a mount namespace they can be denied but not made private.
  - **Decision on `/tmp` and `/dev/shm`:** deny both and set `TMPDIR` to the node's tmp dir, gated on a compatibility test (a cargo
    build, a pnpm install, one claude and one codex turn). Any path that test proves necessary is re-allowed and recorded as a residual.
- **H3 seccomp-bpf denylist (R5).** Its job is kernel attack-surface reduction: every tenant shares one kernel. Same-uid ptrace is H1's job.
  - The filter first checks the architecture and **kills on a non-native arch**, and it denies the x32 ABI (`nr & __X32_SYSCALL_BIT`).
    Otherwise a denylist is bypassed via x32 or the `int 0x80` compat numbers.
  - Denied: `ptrace`, `process_vm_readv/writev`, `process_madvise`, `pidfd_getfd`, `kcmp`, `kexec_*`, `bpf`, `perf_event_open`,
    `userfaultfd`, `keyctl`, `add_key`, `request_key`, `io_uring_setup/enter/register`, `mount`, `umount2`, `pivot_root`, `chroot`,
    `fsopen`, `fsconfig`, `fsmount`, `fspick`, `move_mount`, `open_tree`, `mount_setattr`, `name_to_handle_at`, `open_by_handle_at`,
    `personality`, `modify_ldt`, `iopl`, `ioperm`, `setns`.
  - `unshare` and `clone` are filtered on argument 0 for namespace flags. `clone3` returns `ENOSYS`, because its flags live in a struct
    the filter can't read; libc falls back to `clone`.
  - The layer PR carries a table: each entry, and whether Podman's `containers-default` profile already blocks it. Where it does, the
    entry still earns its place: it keeps us safe if Railway loosens its profile.
- **H4 per-project cgroup (R8).** This closes 060 on Railway, if the cgroupfs is writable (§7.3).
  - Create `wheel/<project>` with `memory.max`, `memory.swap.max=0`, `pids.max` (which counts threads) and `cpu.weight`. The host
    moves the engine in by writing its pid to the project's `cgroup.procs` in `pre_exec` **before** the uid drop (tokio's `Command`
    can't use `CLONE_INTO_CGROUP`). The path is opened before fork, so `pre_exec` only calls `write`.
  - The no-internal-processes rule: enabling controllers in `subtree_control` requires the host itself to move into a leaf first
    (e.g. `wheel/host`). The §7 probe must check that this move is possible, not just that the cgroupfs is writable.
  - **Never chown** the cgroup dir or its `cgroup.procs` to the project uid. Test: a child writing to `../cgroup.procs` gets `EACCES`.
  - If the cgroupfs isn't writable, `isolation()` says `cgroup: unavailable` and 060 stays open with that reason.

**Order:** see §7. PM ruled (2026-12-29): V1 first, as a prod hotfix off `main` (then cherry-picked onto `sdk/dev-reconciled`); then the gate job and V2–V6; VM drivers after V1–V6.

## 4. Disposition of #141, #163, #165

These form the **self-hosted docker arm** (wheeld + docker socket proxy, unix-socket engine channel). They don't run on Railway, because
Railway has no daemon, so they are **off the production critical path**. They remain the right shape for VPS deployments and the only
route to gVisor (M5) on a host we control.

- **#141 (plan)**: compatible with this seam. Its "refuse to boot rather than downgrade" rule becomes the general `isolation()` minimum.
  Recommend merging the plan once Morgan decides that self-hosted docker remains a supported deployment.
- M1/M2 of #141 are already in tree (`host/docker_proxy/`, wheeld `docker_arm`).
- **#163 (M3a proxy run-root, 12 commits) and #165 (M3b docker backend uses it, 2 commits)** target the old `crates/wheel-host`
  path, so they can't be rebased. Once Morgan decides: **port by hand** into the docker driver under `crates/wheel-engine/src/host`
  and close the old PRs. Salvage: run-root validation and the exact-`Binds` check, the project ceiling (volumes counted, creates
  serialised), the unix-channel `DockerSandbox`, the run root inside `spec_hash`, and their tests. **On hold pending Morgan** (unchanged).
- On a KVM-capable host this plan prefers the Firecracker driver (a separate kernel per project) over docker + runsc. The docker arm still serves cheap single-tenant VPS installs.

## 5. CI strategy per driver

| Driver | CI | What proves it |
|---|---|---|
| **Conformance suite** (generic over `dyn Sandbox`). **Adversary G:** the existing docker driver persists `Secrets` in its container config today, so it will **fail** the "no secret in an at-rest artifact" case. Decision: documented exemption for docker until E1 lands, then docker gets the same fix (secrets over the run-root unix channel, never in the create body). The test is marked with that exemption by name, not skipped | every driver below runs it | Provision is idempotent; start means healthy; stop converges; destroy removes data; data survives restart; restart after secret rotation yields the new secret; no secret on disk or argv; the transport connects; orphans are re-adopted or killed. On a fake driver every PR |
| Trait / `EngineEndpoint` / `isolation()` | unit, every push | Fake drivers already exist (`host_proxy*.rs`, `host_host_api.rs`). Table test: every endpoint variant goes through the single `connect`; boot refuses when the reported isolation is below the configured minimum |
| `process` | GitHub Actions Linux runner, root job (existing `WHEEL_CI_HAS_ROOT` pattern; in the gate job, **not running as root is a FAIL**, not a skip), every push | Conformance suite and the existing per-project uid-drop tests, plus every H-layer's named tests. **Each test is mutation-checked**: remove the layer and a named test fails |
| **H-layer ABI gate (R6), required before the first H-layer merges** | every push. The runner boots a **pinned kernel at or above prod's Landlock ABI (7)** under KVM (virtme-ng or qemu; standard runners expose `/dev/kvm`, to be verified) | The H-tests run there with **zero skips allowed**: the job fails if the skip count is > 0. GitHub's own ubuntu-24.04 kernel is ABI 4–5, so without this job every ABI-6 scoping test would be skipped on every push and never fail. The ABI each test requires comes from **the same constant** as the boot-time isolation minimum, not from per-test annotations |
| `docker` | existing fake-daemon harness every push; real docker on GH runners nightly | Conformance suite; #141's admission/refusal tables; M3 isolation script run from inside a tenant |
| `docker` + `runsc` | nightly; runsc needs no KVM and installs on hosted runners | Conformance suite; one cargo build and one harness turn under runsc vs runc (wall time, RSS). A measurement, then a gate once adopted |
| `firecracker` | Fake-VMM tests every push (no KVM). Real VMs behind `WHEEL_TEST_FIRECRACKER=1`; GitHub's x64 Linux runners may expose `/dev/kvm` (**verify before buying a self-hosted runner**) | Conformance suite; secrets absent from VMM argv (`/proc/<vmm>/cmdline` scan) and from the disk image. Gated on `/dev/kvm`, with `WHEEL_CI_HAS_KVM=1` turning its absence into a FAIL so a skip can't pass. **No VM driver lands without this job green** |
| Prod | — | At boot the host logs `isolation()`; QA's Railway smoke asserts `meets_minimum` on `/healthz` and the expected layers on the bearer-gated isolation detail (R7) |

## 6. The optional VM driver (Morgan's ruling, 2026-12-29)

> "VM isolation being an optional component is the whole point. Build it, then i'll test it locally." (Morgan, via PM)

The VM driver is therefore **optional and opt-in**. It sits beside the hardened process driver. Production stays on process + H1–H4 until
someone deliberately runs a KVM-capable host. Moving wheel-host off Railway is no longer a precondition for building it, only for
deploying it to production (that move is shaped like 048's, and it remains a separate decision).

### 6.1 First backend: Firecracker

| | Firecracker | Cloud Hypervisor | QEMU/KVM |
|---|---|---|---|
| Built for | multi-tenant serverless (AWS Lambda/Fargate) | general cloud VMs | everything |
| Device model / attack surface | smallest: virtio-net, virtio-block, vsock, serial, balloon | small, but adds virtio-fs, PCI, hotplug, vhost-user | largest |
| Host-side confinement shipped with it | **`jailer`**: chroot, its own uid/gid, cgroup, seccomp per VMM, new pid/net namespaces | none bundled (bring your own) | none bundled |
| Host↔guest control channel | vsock as a host unix socket + `CONNECT <port>` (matches §2 Change 1) | the same scheme | `AF_VSOCK` (`vhost-vsock`) |
| Boot / memory overhead | ~125 ms, a few MiB per VM | similar | slower, heavier |
| What we'd give up | virtio-fs (not wanted, §2), memory hotplug, PCI passthrough | — | — |

**Recommendation: Firecracker.**
- It has the smallest device model of the three, and it was built for running mutually hostile tenants.
- `jailer` provides the per-VMM uid, chroot, cgroup and seccomp that §2 asks for anyway, so we don't build that ourselves.
- Its vsock-over-unix-socket scheme fits the single `connect()` from Change 1.
- Fast boot and low overhead fit idle parking and the operator's compute-frugality directive.
- Everything it lacks is something this plan has already declined: virtio-fs, hotplug, and snapshots (refused because of the secrets they would hold).

Cloud Hypervisor is the fallback if a later requirement needs a device Firecracker lacks. The engine-side code (guest image, vsock
forwarder, secrets push, conformance suite) carries over between them. Only the VMM control client is backend-specific.
QEMU is not proposed.

### 6.2 Shape of the driver (`SANDBOX_BACKEND=firecracker`)

- **Selection by host config only.** At boot, the host **refuses to start** with a named reason if any requirement is missing:
  - `/dev/kvm` openable read/write;
  - the `firecracker` and `jailer` binaries at the configured paths;
  - `WHEEL_VM_KERNEL` and `WHEEL_VM_ROOTFS` present and matching their recorded sha256;
  - the tap/NAT prerequisites.

  There is never a fallback to the process driver. A requirement missing at boot is a refusal, and `isolation()` reports `vm` only when a VM actually ran.
- **Per project:** one jailed Firecracker VMM under its own uid (from `allocate_uid`). It has:
  - one sparse ext4 data image (`/data/projects/<id>/disk.img`) for the guest's `/data`;
  - the shared read-only rootfs and kernel;
  - vCPU/RAM from the shared `ResourceLimits`.
- **Guest:** PID 1 `tini` → a vsock→unix forwarder → `wheel-engine` listening on `unix:///run/wheel/engine.sock`. The engine does its
  own node handling inside the guest, including the vault-isolation spawn path (§3), which applies here unchanged.
- **Secrets (adversary E):**
  - **Host-initiated** push to a vsock listener owned by guest init. The listener exists only before the engine and any agent start,
    then closes. A guest-initiated pull, or a listener that outlives boot, could be dialled by agent code in the guest.
  - In the guest, secrets reach **the engine only** (exec env or a pipe fd; nothing left on tmpfs, §6.5 S2), never the kernel cmdline, the rootfs, MMDS or a snapshot.
  - V1–V3 apply in-guest as well. The guest has no per-node uids either.
- **The host never mounts a tenant's data image (adversary F).** Backup = copy the file; restore = attach it to a VM. Mounting a
  tenant-crafted ext4 with the host kernel is a known escape class.
- **Network:** one tap per VM, NAT out, and a host nftables table: the guest may reach global unicast only, and nothing on the
  host or another tap (§3's H2 rules, enforced from outside).
- **Guest image pipeline:** `make vm-guest` builds the guest image.
  - The rootfs is `Dockerfile.host` exported into an ext4 image (`mkfs.ext4 -d`), with the forwarder and receiver added.
  - The kernel is Firecracker's recommended guest config, pinned.
  - Both get sha256s recorded for the boot check.
- **Lifecycle:**
  - `stop` = graceful guest shutdown over vsock, then kill the VMM.
  - `destroy` = remove the jail and the data image.
  - `list` keys on `host.db` + pidfd + the VMM uid, never on files in the jail root (§6.5 T2d); re-adopt or kill.
  - Spec drift (kernel, rootfs or limits hash changed) = recreate on the next start.

### 6.3 Tests (Morgan's ruling: CI without KVM; real VMs behind a flag)

- **CI, no KVM, every push:**
  - unit tests for config/refusal paths (each missing requirement → its named refusal);
  - the Firecracker API client against a **fake VMM**: Firecracker's API is HTTP over a unix socket, so a fake is a small axum server
    that records calls;
  - the vsock `CONNECT` handshake against a fake uds;
  - the secrets receiver protocol;
  - the generic conformance suite on the fake.
- **Real VM, behind `WHEEL_TEST_FIRECRACKER=1`**, run by Morgan or locally on a KVM box:
  - the full conformance suite against real VMs;
  - no secret in `/proc/<vmm>/cmdline`, in the jail, or in the data image (`grep` the image for the secret's bytes);
  - the guest can't reach the host's listeners or another VM's tap;
  - the data image survives a restart.

  On a runner flagged `WHEEL_CI_HAS_KVM=1`, a missing `/dev/kvm` is a FAIL.

### 6.4 Local setup and smoke (for Morgan)

Morgan's test box is **plain Linux with `/dev/kvm`** (PM, 2026-12-29), and these steps assume exactly that. macOS, including
nested virtualisation inside a Linux VM on a Mac, is out of scope and unverified.

1. Check KVM: `ls -l /dev/kvm` and `grep -cE 'vmx|svm' /proc/cpuinfo` (non-zero). Make sure your user can open `/dev/kvm` (the `kvm` group).
2. Fetch the pinned VMM: `scripts/vm/fetch-firecracker.sh`. It downloads the pinned release of `firecracker` + `jailer` and verifies the sha256.
3. Build the guest: `make vm-guest` → `target/vm/vmlinux`, `target/vm/rootfs.ext4`, `target/vm/SHA256SUMS`.
4. Unit and fake-VMM tests: `cargo test -p wheel-engine firecracker`.
5. Real-VM tests: `sudo -E WHEEL_TEST_FIRECRACKER=1 cargo test -p wheel-engine --test sandbox_firecracker -- --test-threads=1`.
   They need root for the jailer, tap and nftables.
6. End to end: `sudo -E SANDBOX_BACKEND=firecracker WHEEL_VM_KERNEL=target/vm/vmlinux WHEEL_VM_ROOTFS=target/vm/rootfs.ext4 wheeld`, then:
   - create a project and start it;
   - query the host's bearer-gated isolation detail and confirm it lists `vm`;
   - place an agent and send it a message;
   - `ps -o user,cmd -C firecracker` shows a jailed VMM under a project uid;
   - `stop` → the VMM is gone; `start` → the data is still there; `destroy` → the jail and disk image are gone.
7. Negative check: run the same command as a user who cannot open `/dev/kvm`. wheeld must exit at boot naming `/dev/kvm`. It must not start on the process driver.

### 6.5 Adversary's §6 requirements (review of 95537f2, binding)

Inside the guest, every node shares the engine's uid as well. So V1–V3 run in-guest, and E applies (§6.2).

**Secrets push**
- **S1 (High), the boot path trusts nothing in `/data`.** tini → receiver → forwarder → engine executes and parses nothing under
  `/data`, which a previous run's agent could have written. The rootfs, including `/etc/ld.so.preload` and `PATH`, is read-only.
  The engine's `PATH` puts no `/data` dir ahead of the rootfs.
  Test: plant an executable and a profile in `/data`, reboot, and assert neither ran before the engine.
- **S2 (High), no file left behind.** The receiver hands the secrets to the engine as an exec env or a pipe fd, unlinks anything it
  wrote before the exec, and exits. The engine applies V1 in the guest.
- **S3 (Medium), one push per boot, ever.** The receiver closes its listener after exactly one accepted connection. An engine exit in
  the guest powers the VM off; the host restarts the VM and pushes fresh. The push uses a vsock port < 1024. A receiver that re-listens
  could be dialled, or pre-bound, by agent code over `VMADDR_CID_LOCAL`.

**vsock trust**
- **T1, filesystem permissions are the authentication.** The jail dir and its vsock uds are 0700 to the jail uid/root, and the receiver
  and shutdown handler accept only host-initiated connections on fixed ports. Test with a second local user: they can't connect.
- **T2 (High), the host treats every vsock byte as hostile.** A guest-kernel escape means root in the guest.
  - (a) No guest-initiated host listener (Firecracker's `<uds>_<port>` files), ever, without its own reviewed design.
  - (b) The proxy applies the same parse and size limits to vsock as to tcp/unix, and never relays guest-supplied `x-wheel-*`
    headers back to the API.
  - (c) `isolation() = vm` comes from what the host launched, never from what the guest reports.
  - (d) `list()` keys on `host.db` + pidfd + the VMM uid, never on files in the jail root, which the VMM uid can write (extends D).

**Guest image**
- **R1 (High), a shared rootfs is read-only everywhere.** It is attached `is_read_only: true` in every VM's drive config. Each jail gets a
  read-only hard link to a root-owned 0444 file, and the sha256 is checked at every VM start, not just at host boot.
  Test: a guest writes to `/`, and the host-side sha256 is unchanged.
- **R2, the guest is built from a dedicated stage.** It comes from the host stage minus `wheel-host` and host-only config, never the full
  host image. `make vm-guest` fails the build on a secret scan of the exported tree:
  - gitleaks or equivalent;
  - no `.git` dirs;
  - no `~/.cargo/credentials*`, `~/.npmrc`, `~/.config/gh` or `~/.docker/config.json`;
  - no image ENV keys matching `*TOKEN|*SECRET|*KEY`.

  Any fetch that needs credentials uses BuildKit `--mount=type=secret`.
- **R3 (Low), no shared per-instance identity.** `/etc/machine-id` is empty and the guest runs no sshd, so no host keys or generated
  keypairs end up identical across tenants.

**Other**
- **N1 (Medium), network.** Beyond "global unicast only", the guest is explicitly blocked from:
  - the host's own public v4/v6 addresses;
  - other taps' subnets;
  - the NAT gateway, except DNS.

  Also: per-tap anti-spoofing (`iif tap-X` ⇒ `saddr` must be X's IP), no bridge between taps, and RA/DHCP from the guest dropped.
  DNS comes from a resolver pinned to the tap IP and port 53 only, and that listener is named as host surface.
- **N2 (Medium), disk.** The data image size is capped at create, and its apparent size counts against the disk floor, so a sparse
  image can't fill `/data`, where `host.db` lives. The host never mounts it (F). The "grep the image" test reads the raw file.
- **N3 (Low), jailer config.** No balloon device. The jailer's seccomp level and cgroup values are pinned in config.
- **N4 (Low), root and binaries.** `sudo -E wheeld` is acceptable for Morgan's local test only. Anything beyond that factors the root
  steps (jailer, tap, nft) into a minimal helper. `fetch-firecracker.sh` pins its sha256 in the repo, never fetched alongside the binary.

### 6.6 Milestones (each its own PR; adversary reviews each)

- **FC0:** §2 Changes 1–4 + the conformance suite (shared with the process work).
- **FC1:** guest image pipeline (R1–R3) + vsock forwarder + secrets receiver (S1–S3) + in-guest V1–V3.
- **FC2:** driver lifecycle + jailer (T1, T2, N2, N3) + the boot refusals + the fake-VMM tests.
- **FC3:** tap/NAT/nftables egress (N1).
- **FC4:** real-VM test suite + the §6.4 docs (N4), verified on a KVM box.

Morgan's local test is the acceptance gate for FC4.

## 7. Order and ownership

PM rulings, 2026-12-29: the scope is vault isolation (V1–V6); V1 ships first as a prod hotfix off `main`; VM drivers come after V1–V6.

0. **V1** (engine `PR_SET_DUMPABLE 0` + `RLIMIT_CORE=0` at startup): sdk-runtime, a **prod hotfix off `main`** (alongside the host.db fix,
   finding 066), adversary + QA review the exact SHA, PM PRs it to `main`, then it is cherry-picked onto `sdk/dev-reconciled`.
   It closes P1 on prod at the next redeploy. PM picks the window. It doesn't wait for the rest of this plan.
1. **Adversary clears this plan.** No V2+ code before that.
2. **R6/V6 ABI gate job** (§5): a pinned kernel at Landlock ABI ≥ 7 under KVM, zero skips. It must be green before V2/V3 merge.
   sdk-runtime builds it; QA reviews it (CI config).
3. **V2–V6** (§3 "Requirements"): the per-child Landlock allowlist and nested domain, the single spawn path with its scanner test,
   CLOEXEC, HardRequirement, and Change 2 (`isolation()`, truthful, R7). sdk-runtime implements; adversary reviews each PR.
4. **E1** (engine secrets on a pipe fd, not env): defence in depth behind V1. sdk-runtime, after V3.
5. **Script gate:** swap `uids_prove_isolation` for the §3 predicate (sdk-runtime, after V4, adversary review). Turning it on stays PM/Morgan's call.
6. **Firecracker driver FC0–FC4** (§6.6), after V1–V6. FC0 = seam Changes 1, 3 and 4 + the conformance suite (sdk-runtime; sdk-core reviews
   types; api told about the proxy edit). sdk-core owns the guest-side forwarder and receiver if split into a crate; api owns
   tap/nftables with sdk-runtime. Morgan's local run gates FC4.
7. **Later hardening, outside vault scope:** H2, H3, then H4 once the root-only cgroupfs probe answers (060).
8. #141/#163/#165: on hold for Morgan; once he decides, port #163/#165 by hand (§4).
