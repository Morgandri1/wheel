#!/usr/bin/env bash
# Copyright Morgan Metz
# Licensed under the PolyForm Noncommercial License 1.0.0.
# See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

# infra/vps/lib/require-readable-mounts.sh guards the files compose.yml bind-mounts into containers
# that cannot override their mode. Two ways it could quietly stop guarding: its list drifts from
# compose.yml (a new mount goes unchecked), or a case it must refuse gets through. Both are checked
# here, without docker.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
vps="$here/../vps"
# shellcheck source=/dev/null
. "$vps/lib/require-readable-mounts.sh"
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fail=0

# --- drift: the list must be exactly compose.yml's `- ./<file>:` bind-mount sources -------------
listed=$(printf '%s\n' "${WHEEL_BIND_MOUNTED_FILES[@]}" | sort -u)
mounted=$(grep -oE '^[[:space:]]*- \./[^:]+' "$vps/compose.yml" | sed 's|.*- \./||' | sort -u)
if [ -n "$mounted" ] && [ "$listed" = "$mounted" ]; then
    echo "ok   list matches compose.yml's bind mounts"
else
    echo "FAIL list drifted from compose.yml — listed: [$(echo $listed)]; compose.yml mounts: [$(echo $mounted)]"
    fail=1
fi

# --- behaviour ------------------------------------------------------------------------------------
fresh() { # a checkout as umask 022 leaves it
    rm -rf "$tmp/c"; mkdir "$tmp/c"
    (umask 022; for f in "${WHEEL_BIND_MOUNTED_FILES[@]}"; do echo x > "$tmp/c/$f"; done)
}
expect() { # name, expected exit
    wheel_require_readable_mounts "$tmp/c" >/dev/null 2>&1; got=$?
    if [ "$got" = "$2" ]; then echo "ok   $1 -> $got"; else echo "FAIL $1: expected $2, got $got"; fail=1; fi
}
fresh;                                              expect readable 0
fresh; chmod 600 "$tmp/c/Caddyfile";                expect owner-only 1
fresh; rm "$tmp/c/preflight.sh";                    expect missing 1
# The dangerous one: a symlink to a perfectly world-readable file must still be refused, because
# docker mounts the target, not the link.
fresh; echo x > "$tmp/outside"; chmod 644 "$tmp/outside"
rm "$tmp/c/Caddyfile"; ln -s "$tmp/outside" "$tmp/c/Caddyfile"; expect symlink-to-readable 1
exit $fail
