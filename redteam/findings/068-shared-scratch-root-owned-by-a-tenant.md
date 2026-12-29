# 068 — `/tmp/wheel-scratch` is owned by whichever tenant spawned first

**Severity:** High in a multi-tenant deployment (cross-tenant code execution). Latent today, because Morgan ruled the deployment
single-project. **Status:** fix CLEARED at sdk-runtime 30e04b6 (host-owned 0711 parent, host-created 0700 per-project dir, engine re-check, per-agent
TMPDIR); not yet on `main`. Hard gate before a second tenant. Reported by sdk-runtime (metadata) and confirmed by adversary from source, 2026-12-29.

## Defect
`supervisor/mod.rs:590` `scratch_root()` = `/tmp/wheel-scratch/<project_id>`. The engine creates it with `create_dir_all` under its own
project uid, so the shared parent `/tmp/wheel-scratch` belongs to the first project that ever spawned a child, at mode 0755 with no
sticky bit. On prod it is owned by uid 21088. `private_scratch_dir` hardens only the leaf (`cargo-target/`, `tmp/`: 0700, not a
symlink), and only at spawn.

## Exploit (multi-tenant; reasoned from source, not run)
The parent's owner (tenant A) can rename any entry in it. While victim B's agent is running, A renames
`/tmp/wheel-scratch/<B>` away and puts its own `<B>` there, with `cargo-target` and `tmp` pointing at A-controlled dirs.
B's running processes resolve `CARGO_TARGET_DIR`/`TMPDIR` by path, so B's next `cargo build` runs A-planted build-script
binaries and proc-macro dylibs as B's uid, with B's env and vault values. B's temp files land where A can read them. The
spawn-time symlink check only catches it at B's NEXT spawn. Even without a race, A can deny service: B's `create_dir_all`
gets EACCES under A's 0755 parent, so B cannot spawn.

## Fix
- The host (root) creates `/tmp/wheel-scratch` as root:root 0711 at boot. Better still, put scratch under a root-owned dir that
  isn't `/tmp`.
- The host creates `<id>` itself (owned by the project uid, 0700) before dropping privileges, as `make_owned_dir` does for the
  project dir.
- The engine refuses to start children unless the parent is root-owned and not group/other-writable, and `<id>` is its own uid
  at 0700.
- Tests: a parent owned by a non-root uid refuses; an `<id>` owned by another uid refuses.

## What would make me wrong
The finding is wrong if `/tmp/wheel-scratch` is created by root at image build or boot (it isn't: there is no reference outside
`supervisor/mod.rs`), or if every project shares one uid range (the scratch race is then moot, but the deployment is not multi-tenant
either).
