#!/bin/sh
# One image, two roles (§4b). The docker sandbox backend runs WHEEL_ROLE=engine;
# the sandbox supervisor runs WHEEL_ROLE=host.
#
# The roles need different privilege, which is why nothing is dropped here and the image has no
# `USER` line:
#
#   engine — started as root, it is handed to `wheel-host engine-entry`, which lays out the volume
#            and drops to the project's uid block (finding 070). Started unprivileged with a block,
#            it is refused here: nothing would lay the volume out or drop. Started unprivileged
#            without one, it runs as is, and the engine refuses unless WHEEL_ISOLATION=shared_uid.
#            The engine itself must never be root: `--permission-mode bypassPermissions` is refused as root in a way
#            indistinguishable from "not logged in".
#   host   — must be ROOT when SANDBOX_BACKEND=process. It chowns each project's 0700 tree and
#            setuids every engine to that project's own uid; unprivileged it can do neither, and
#            would leave every project's data owned by one shared user.
#
# Both roles run under tini as PID 1: orphaned agent descendants (git, shells, harnesses) are
# reparented to PID 1, and neither binary reaps processes it did not spawn. For the engine role
# with a block, engine-entry starts tini after its drop.
set -eu

case "${WHEEL_ROLE:-engine}" in
  engine)
    if [ "$(id -u)" = "0" ]; then
      exec /usr/local/bin/wheel-host engine-entry "$@"
    fi
    if [ -n "${WHEEL_UID_BASE:-}" ]; then
      echo "wheel: WHEEL_UID_BASE is set, so the engine role must start as root, not uid $(id -u)" >&2
      exit 2
    fi
    exec /usr/bin/tini -- /usr/local/bin/wheel-engine "$@" ;;
  host)
    if [ ! -x /usr/local/bin/wheel-host ]; then
      echo "wheel: WHEEL_ROLE=host but wheel-host is not in this image" >&2
      exit 2
    fi
    # Deliberately not dropped: see above. The host drops privilege per child instead.
    if [ "${SANDBOX_BACKEND:-docker}" = "process" ] && [ "$(id -u)" != "0" ]; then
      echo "wheel: SANDBOX_BACKEND=process requires root (it setuids each project's engine)," >&2
      echo "       but this container is running as uid $(id -u)." >&2
      exit 2
    fi
    exec /usr/bin/tini -- /usr/local/bin/wheel-host "$@"
    ;;
  *)
    echo "wheel: WHEEL_ROLE must be 'engine' or 'host', got '${WHEEL_ROLE}'" >&2
    exit 2
    ;;
esac
