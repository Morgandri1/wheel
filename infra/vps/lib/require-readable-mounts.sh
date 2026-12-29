# Copyright Morgan Metz
# Licensed under the PolyForm Noncommercial License 1.0.0.
# See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0
# shellcheck shell=bash

# Sourced by rehearse.sh and deploy.sh. compose.yml bind-mounts three files from the checkout, and
# none of the containers that read them can get past their mode bits: preflight and caddy run as
# root with every capability dropped (no CAP_DAC_OVERRIDE), and verify-signup-gate runs as a
# non-root user. A checkout made under umask 077 therefore fails inside the containers with
# "permission denied" on /preflight.sh or the Caddyfile — which reads like a mount problem and is
# not one. Refusing up front, naming the file, is the clearer failure.

# The files compose.yml mounts from the checkout. Keep in step with its `./…:` volume entries.
WHEEL_BIND_MOUNTED_FILES=(preflight.sh verify-signup-gate.sh Caddyfile)

# wheel_require_readable_mounts <infra/vps dir> — returns 1 (after saying which file and how to
# fix it) if any bind-mounted file is a symlink or is not readable by "other".
wheel_require_readable_mounts() {
    local dir="$1" f perms bad=0
    for f in "${WHEEL_BIND_MOUNTED_FILES[@]}"; do
        # Before -f, which follows links. A symlink is refused outright: `ls -l` reports the link's
        # own mode (always lrwxrwxrwx, so it would pass below), and docker mounts its TARGET — an
        # arbitrary host path, into containers that run as root.
        if [ -L "$dir/$f" ]; then
            echo "$dir/$f is a symlink; compose.yml would mount its target, an arbitrary host path," \
                "into a root container. Replace it with the regular file from the checkout." >&2
            bad=1
            continue
        fi
        if [ ! -f "$dir/$f" ]; then
            echo "$dir/$f is missing; compose.yml bind-mounts it" >&2
            bad=1
            continue
        fi
        perms="$(ls -l "$dir/$f")"
        # The 10 mode characters come first; some platforms append `@` or `+` after them, so this
        # reads the "other read" position rather than the whole field.
        if [ "${perms:7:1}" != r ]; then
            echo "$dir/$f is not world-readable (${perms:0:10}). The containers that read it run as" \
                "root with no capabilities, or as a non-root user, so they cannot override that." \
                "Fix: chmod o+r '$dir/$f' — or re-clone with umask 022." >&2
            bad=1
        fi
    done
    return "$bad"
}
