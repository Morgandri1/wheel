# Plan: sandbox drivers (task 26)

**Status:** draft for adversary review. No driver code is written until adversary signs off on this plan.
**Owner:** sdk (plan, trait seam). Implementation goes to sdk-runtime, with api for host/infra.
**Inputs:** api's read-only capability probe of the production wheel-host (2026-12-29); the `Sandbox` trait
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

## 2. Is `Sandbox` the right seam? Yes, with three small changes

Today's trait covers project-level lifecycle: `provision/start/stop/restart/destroy/status/engine_base`. A VM, gVisor or hardened-process
driver still has exactly that lifecycle. Taking each concern from the task brief in turn:

| Concern | Today | VM / gVisor driver | Verdict |
|---|---|---|---|
| **Control channel** | `engine_base() -> String`. The proxy parses `http://` and `unix://` | A VM needs vsock (`cid:port`), or a unix socket forwarded by the VMM (Firecracker exposes a vsock as a host unix socket, so this works without a new transport) | **Change 1:** make it typed. `fn engine_addr(&self, id) -> EngineAddr { Tcp(Url), Unix(PathBuf), Vsock{cid, port} }`. String parsing in the proxy is where transport bugs hide. Vsock is added only when a VM driver lands; the enum makes it a compile error everywhere at once |
| **Data volume** | Driver-private (`/data/projects/<id>` 0700, `wheel-p-<id>-data`) | A disk image or virtio-fs share, also driver-private | Fits. `provision`/`destroy` already own it |
| **rlimits / cgroups** | Driver-private (process: setrlimit after the drop) | The VM's own memory and vCPU sizing | Fits. Limits are a driver concern. The *values* come from one `ResourceLimits` struct in host config, shared by every driver, so a project's limits don't change when its driver does |
| **F007 per-node uid** | The engine drops each child to `base+1+n`. The process driver gives the engine a uid range; docker gives it container root | Inside a VM the engine is root in the guest and does the same drops | Fits unchanged. **Invariant:** per-node uid separation is the engine's job, never the driver's, so it holds identically under every driver |
| **Secrets delivery** | `Secrets` passed to `provision`/`start`; env for process and docker | A VM gets them through the config drive or vsock at boot, never on the VMM command line | Fits. A rule every driver states and tests: **no secret on any argv** (VMM, runsc and container create bodies included) |
| **Isolation reporting** | Missing. Nothing says what a driver actually enforced | — | **Change 2:** `fn isolation(&self) -> IsolationReport` lists the layers in force (`uid`, `landlock(abi)`, `seccomp`, `cgroup`, `gvisor`, `vm`). The host logs it at boot, `/host/v1/healthz` returns it, and boot **refuses** when the configured minimum isn't met. No silent downgrade (same rule as #141's "no fallback to embedded") |
| **Shutdown of all** | `EmbeddedSandbox` has its own `shutdown_all` | Docker and VM drivers may let tenants outlive the host | **Change 3:** add an optional `async fn shutdown_all(&self)` with a no-op default, as #141's M1 already proposes. One definition, not two |

None of the three changes forces a migration. Today's four implementations (docker, process, external, embedded) gain `engine_addr`
by wrapping their current string and an `isolation()` that tells the truth. sdk-core reviews the type changes.

## 3. Drivers, and where each one runs

| Driver | Where | Status | Isolation between projects |
|---|---|---|---|
| `process` | **Railway prod**; wheeld natively | exists | uid per project + rlimits |
| `process` + **hardening layer** (this plan, H1–H4) | Railway prod | new | + Landlock + seccomp + per-project cgroup (if writable) |
| `docker` | self-hosted (VPS compose) | exists; arm in #141/#149/#163/#165 | container + proxy-gated daemon |
| `docker` + `runsc` | self-hosted, where the daemon allows a runtime | #141 M5 (measure first) | + user-space kernel |
| `microvm` (Firecracker or Cloud Hypervisor) | self-hosted **with /dev/kvm** only | not started; gated on §6 | a separate guest kernel |
| `external`, `embedded` | dev; wheeld | exist | none / uid |

**The production critical path is the hardening layer.** It is the only stronger isolation Railway allows, and it is cheap.

### Hardening layer for `process` (implementation: sdk-runtime; review: adversary)

It is applied in the engine's pre-exec path after the uid drop, alongside today's NNP/rlimits, and it covers **both** the engine
process and every node child. Every step is probed at boot and reported through `isolation()`. A step the kernel can't apply is
reported as missing, never skipped quietly.

- **H1 Landlock filesystem.** An engine may read the image's read-only paths (`/usr`, `/lib*`, `/etc`, `/opt`, `/bin`, the toolchains)
  and read/write only `/data/projects/<id>`, its `/run/wheel/<id>` and its tmp dir. That holds even if a uid bug lets it chown or
  open another project's file. Node children get their engine's ruleset, minus other nodes' config dirs. This is defence in depth
  on F007, not a replacement for it.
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
- **#163 (M3a proxy run-root) and #165 (M3b docker backend uses it)**: technically sound and reviewed. **On hold pending Morgan's
  decision** (unchanged). They need a rebase onto the typed `EngineAddr` once Change 1 lands; that is a mechanical edit to `engine_base`.
- If Morgan picks the KVM-host move (§6), the docker arm and the microVM driver compete for that host, and this plan recommends microVM
  (a separate kernel per project) over docker + runsc. The docker arm still serves cheap single-tenant VPS installs.

## 5. CI strategy per driver

| Driver | CI | What proves it |
|---|---|---|
| Trait / `EngineAddr` / `isolation()` | unit, every push | Fake drivers already exist in the tests (`host_proxy*.rs`, `host_host_api.rs`). Add a table test: every `EngineAddr` variant round-trips through the proxy; boot refuses when the reported isolation is below the configured minimum |
| `process` | GitHub Actions Linux runner, job run as root (`sudo`), every push | Existing uid-drop tests plus: H1 a child can't open another project's dir even when given its path; H2 can't connect to `:7100`, can't signal another project's pid; H3 `ptrace`/`unshare` return EPERM; H4 `memory.max` is set and an allocation past it is killed inside the project cgroup only. **Every test is mutation-checked**: remove the layer and a named test fails. Runner kernel ABI is probed; a missing ABI fails the job unless the test is marked `requires-abi=N` and the runner reports below N, so a skip is visible in the log, never a silent pass |
| `docker` | existing fake-daemon harness every push; real docker on GH runners nightly | #141's admission/refusal tables; M3 isolation script run from inside a tenant |
| `docker` + `runsc` | nightly, real runner with runsc installed | One cargo build and one harness turn under runsc vs runc (wall time, RSS). A measurement, then a gate once adopted |
| `microvm` | GitHub's standard Linux runners currently expose `/dev/kvm` (**verify before relying on it**); otherwise a self-hosted KVM runner | Boot guest, engine healthy over vsock/uds, F007 drops inside the guest, secrets absent from VMM argv (`/proc/<vmm>/cmdline` scan) |
| Prod | — | At boot the host logs `isolation()`; QA's Railway smoke asserts the expected layers in `/host/v1/healthz` |

## 6. Decision for Morgan (via PM), out of this plan's code scope

Railway caps us at §3's hardening layer. **VM-grade isolation between projects requires moving wheel-host to a KVM-capable host**:
bare metal, or a cloud family that documents nested virtualisation (to be verified per provider). The move is shaped like 048's migration.
API and Postgres stay on Railway; the host becomes a separately hosted HTTPS service behind `WHEEL_HOST_SECRET`, and 048 closes by
construction. New ownership comes with it: OS patching, TLS, backups, monitoring. The hardening layer is worth shipping either way,
because it also hardens the guest side of a future VM.

## 7. Order and ownership

1. **Adversary reviews this plan.** Nothing below starts before that.
2. Changes 1–3 (trait: `EngineAddr`, `isolation()`, `shutdown_all`). sdk-runtime implements; sdk-core reviews types; api told (host owner for the proxy edit).
3. H4 probe: one root-only read on prod (`cgroup.controllers`, `cgroup.subtree_control`, mount rw/ro), run by Morgan or logged by the host at boot. No writes.
4. H1–H3, then H4 if the probe allows. sdk-runtime, one layer per PR, each mutation-checked, each adversary-reviewed.
5. #141/#163/#165: on hold for Morgan; rebase onto `EngineAddr` once he decides.
6. microVM driver: not started until §6 is decided.
