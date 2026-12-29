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
| **F007 per-node uid** | **Not built.** Only per-*project* uids exist (process driver). Nothing in the engine calls setuid/setgid or `pre_exec` (`api/script_routes.rs:128`, `docker.rs:307`); script execution stays gated off for exactly that reason. Inside a project, every node shares one uid | The guest kernel owns in-guest uids, so the driver allocates none for them | Fits once built, and must be built in the **engine**, never the driver, so it holds identically under every driver. It is its own work item (§7), not a side effect of this plan. H1's per-node Landlock domain narrows the gap meanwhile, but it is **not** uid isolation and does not lift the script gate |
| **Secrets delivery** | `Secrets` passed to `provision`/`start`; env for process (`process.rs:133`) and docker (`docker.rs:231`). Docker also **persists** it in the container config on disk | A one-shot push over vsock at boot into the engine's env/tmpfs. Never the rootfs, the kernel cmdline, or Firecracker MMDS (any guest process, agents included, can read MMDS, so the vault key would be exposed). No memory snapshots written to disk | Fits. A rule every driver states and tests: **no secret on any argv or in any at-rest driver artifact** (VMM cmdline, runsc spec, container create body, disk image) |
| **Isolation reporting** | Missing. Nothing says what a driver actually enforced | — | **Change 2:** `fn isolation(&self) -> IsolationReport` lists the layers in force (`uid`, `landlock(abi)`, `seccomp`, `cgroup`, `gvisor`, `vm`). The host logs it at boot, `/host/v1/healthz` returns it, and boot **refuses** when the configured minimum isn't met. No silent downgrade (same rule as #141's "no fallback to embedded") |
| **Shutdown of all** | `EmbeddedSandbox` has its own `shutdown_all` | Docker and VM drivers may let tenants outlive the host | **Change 3:** add an optional `async fn shutdown_all(&self)` with a no-op default, as #141's M1 already proposes. One definition, not two |
| **Re-adoption** | Engines outlive a host restart. Docker lists its own containers (`list_project_containers`), but outside the trait | A VM driver has to re-adopt or kill its VMMs on boot | **Change 4:** `async fn list(&self) -> Vec<(Uuid, Status)>`, so reconcile-on-boot and orphan GC become generic |
| **Spec drift** | Docker hashes the full create spec, secrets included, and recreates on mismatch (`docker.rs:254`, `:375`) | Same requirement for kernel, rootfs and limits | A stated driver obligation, tested by the conformance suite (§5): restarting after a secret rotation must give the new secret |

None of the four changes forces a migration. Today's four implementations (docker, process, external, embedded) gain `endpoint`
by wrapping their current string and an `isolation()` that tells the truth. sdk-core reviews the type changes.

## 3. Drivers, and where each one runs

| Driver | Where | Status | Isolation between projects |
|---|---|---|---|
| `process` | **Railway prod**; wheeld natively | exists | uid per project + rlimits |
| `process` + **hardening layer** (this plan, H1–H4) | Railway prod | new | + Landlock + seccomp + per-project cgroup (if writable) |
| `docker` | self-hosted (VPS compose) | exists; arm in #141/#149/#163/#165 | container + proxy-gated daemon |
| `docker` + `runtime: runsc` or `kata` | self-hosted, where the daemon has the runtime registered | #141 M5 (measure first). **A runtime option on the docker driver, not a new driver.** Note: runsc blocks host unix sockets unless `--host-uds` is set, which the unix engine channel needs | + user-space kernel (gVisor) / guest kernel (Kata) |
| `microvm` (Firecracker or Cloud Hypervisor) | self-hosted **with /dev/kvm** only | not started; gated on §6. Biggest costs: guest egress (tap + NAT + tenant firewall) and a kernel/rootfs build pipeline from `Dockerfile.host` | a separate guest kernel |
| `external`, `embedded` | dev; wheeld | exist | none / uid |

**The production critical path is the hardening layer.** It is the only stronger isolation Railway allows, and it is cheap.

### Hardening layer for `process` (implementation: sdk-runtime; review: adversary)

It is applied in the pre-exec path after the host's per-project uid drop, alongside today's NNP/rlimits, and it covers **both** the engine
process and every node child. Every step is probed at boot and reported through `isolation()`. A step the kernel can't apply is
reported as missing, never skipped quietly.

- **H1 Landlock filesystem.** An engine may read the image's read-only paths (`/usr`, `/lib*`, `/etc`, `/opt`, `/bin`, the toolchains)
  and read/write only `/data/projects/<id>`, its `/run/wheel/<id>` and its tmp dir. That holds even if a uid bug lets it chown or
  open another project's file. Each node child gets a narrower domain: its engine's ruleset minus other nodes' config dirs.
  Since F007 is unbuilt, that is the only filesystem separation between nodes until it lands. It is **not** a substitute for F007:
  the uid, `/proc` visibility and signals stay shared.
- **H2 Landlock network and scoping (ABI ≥ 4/6).** Deny TCP connect to the host's own listener ports (`:7100`, and the API's port if
  co-located). Scope abstract unix sockets and signals to the domain, which closes cross-project `kill` and abstract-socket reach
  even between uids that share a gid.
- **H3 seccomp-bpf.** A denylist on top of the platform's filter: `ptrace`, `process_vm_*`, `kexec*`, `bpf`, `perf_event_open`,
  `userfaultfd`, `keyctl`, `add_key`, `mount`-family, `unshare`/`setns`. A deny-list, not an allow-list, because cargo, node and the harnesses
  need a wide syscall set. An allow-list is a later measurement.
- **H4 per-project cgroup** (closes 060 on Railway if the cgroupfs is writable). Create `wheel/<project>` under the host's cgroup
  with `memory.max`, `memory.swap.max=0`, `pids.max` and `cpu.weight`, and move the engine in before exec (`clone3` with `CLONE_INTO_CGROUP`).
  If it isn't writable, `isolation()` says `cgroup: unavailable` and 060 stays open with that reason.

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
- If Morgan picks the KVM-host move (§6), the docker arm and the microVM driver compete for that host, and this plan recommends microVM
  (a separate kernel per project) over docker + runsc. The docker arm still serves cheap single-tenant VPS installs.

## 5. CI strategy per driver

| Driver | CI | What proves it |
|---|---|---|
| **Conformance suite** (generic over `dyn Sandbox`) | every driver below runs it | Provision is idempotent; start means healthy; stop converges; destroy removes data; data survives restart; restart after secret rotation yields the new secret; no secret on disk or argv; the transport connects; orphans are re-adopted or killed. On a fake driver every PR |
| Trait / `EngineEndpoint` / `isolation()` | unit, every push | Fake drivers already exist (`host_proxy*.rs`, `host_host_api.rs`). Table test: every endpoint variant goes through the single `connect`; boot refuses when the reported isolation is below the configured minimum |
| `process` | GitHub Actions Linux runner, root job (existing `WHEEL_CI_HAS_ROOT` pattern), every push | Conformance suite, existing per-project uid-drop tests, plus: H1 a child can't open another project's dir even when given its path; H2 can't connect to `:7100`, can't signal another project's pid; H3 `ptrace`/`unshare` return EPERM; H4 `memory.max` is set and an allocation past it is killed inside the project cgroup only. **Every test is mutation-checked**: remove the layer and a named test fails. Runner kernel ABI is probed; a missing ABI fails the job unless the test is marked `requires-abi=N` and the runner reports below N, so a skip is visible in the log, never a silent pass |
| `docker` | existing fake-daemon harness every push; real docker on GH runners nightly | Conformance suite; #141's admission/refusal tables; M3 isolation script run from inside a tenant |
| `docker` + `runsc` | nightly; runsc needs no KVM and installs on hosted runners | Conformance suite; one cargo build and one harness turn under runsc vs runc (wall time, RSS). A measurement, then a gate once adopted |
| `microvm` | GitHub's x64 Linux runners may expose `/dev/kvm` (**verify before buying a self-hosted runner**) | Conformance suite; secrets absent from VMM argv (`/proc/<vmm>/cmdline` scan) and from the disk image. Gated on `/dev/kvm`, with `WHEEL_CI_HAS_KVM=1` turning its absence into a FAIL so a skip can't pass. **No VM driver lands without this job green** |
| Prod | — | At boot the host logs `isolation()`; QA's Railway smoke asserts the expected layers in `/host/v1/healthz` |

## 6. Decision for Morgan (via PM), out of this plan's code scope

Railway caps us at §3's hardening layer. **VM-grade isolation between projects requires moving wheel-host to a KVM-capable host**:
bare metal, or a cloud family that documents nested virtualisation (to be verified per provider). The move is shaped like 048's migration.
API and Postgres stay on Railway; the host becomes a separately hosted HTTPS service behind `WHEEL_HOST_SECRET`, and 048 closes by
construction. New ownership comes with it: OS patching, TLS, backups, monitoring. The hardening layer is worth shipping either way,
because it also hardens the guest side of a future VM.

## 7. Order and ownership

1. **Adversary reviews this plan.** Nothing below starts before that.
2. Changes 1–4 (trait: `EngineEndpoint` + one `connect`, `isolation()`, `shutdown_all`, `list`) and the generic conformance suite. sdk-runtime implements; sdk-core reviews types; api told (host owner for the proxy edit).
3. H4 probe: one root-only read on prod (`cgroup.controllers`, `cgroup.subtree_control`, mount rw/ro), run by Morgan or logged by the host at boot. No writes.
4. H1–H3, then H4 if the probe allows. sdk-runtime, one layer per PR, each mutation-checked, each adversary-reviewed.
5. #141/#163/#165: on hold for Morgan; once he decides, port #163/#165 by hand (§4).
6. **F007 per-node uid drops in the engine**: a separate, prerequisite-grade item (sdk-runtime), its own plan and adversary review. It also lifts the script gate.
7. microVM driver: not started until §6 is decided.
