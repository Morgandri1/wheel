# Changelog

All notable changes to Wheel are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow semantic versioning as described in
`docs/plans/releases-and-flags.md` §1: one workspace version for the whole deployment, `vX.Y.Z` tags only on `main`,
and while the version is 0.x a breaking change bumps the minor and is marked **BREAKING**.

Every PR that changes `crates/` or `web/` adds one line under `[Unreleased]`, naming its flag if it has one.
The release PR turns `[Unreleased]` into `[X.Y.Z] - YYYY-MM-DD`.

Sections: Added, Changed, Fixed, Security, Flags (stage moves such as `name: off → beta`), Removed.

The repository is public and `[Unreleased]` is written before a fix reaches production. So until the release
that ships it, a Security line stays generic (for example "hardened host file permissions"): no finding number,
path, exploit or affected configuration. The release PR adds the detail when it cuts the version.

## [Unreleased]

### Added
- One workspace version (`[workspace.package] version`) shared by every crate, and this changelog.
- A runtime flag registry in wheel-core (`wheel_core::flags`): typed flags, `WHEEL_FLAGS` parsing, the layered
  resolver and the exported `docs/schema/flags.json`. The registry is empty; nothing is gated yet.
- `UID_RANGE_END` bounds the process backend's project uids (default 2^30). The host warns when 80 % of the range is used.
- CI checks that every crate and tag carries the workspace version, and that a PR changing `crates/` or `web/` adds a line here (or is labelled `no-changelog`).
- The vault inspector warns before you store a Wheel API token in a vault.

### Fixed
- An agent's `TMPDIR` is now short enough for unix sockets (ssh-agent, gpg-agent, tmux, test runners) to bind under it.
- A failed agent start, restart or context clear now says why (a missing program or working directory names it), without quoting stored configuration.
- The Builder borrows an agent's credential exactly as that agent's own spawn would, with no fallback account.
- The post-deploy check lists the API checks it skips by name when no API URL is configured.

### Security
- Hardened how the host allocates and cleans per-project resources.
- The board-apply plan digest now covers every field of a new node, in a canonical key order.

### Removed
- The unused OpenAI-compatible agent adapter (`adapters-http`), unused wheel-core features (`http`, `process`, `net`) and unused types (`AgentMessage`, `AddressKind`, `JsonCodec`).

## [0.1.0]

Everything before release tagging began. There is no tag for 0.1.0; v0.2.0 is the first tag.
