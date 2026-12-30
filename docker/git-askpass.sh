#!/bin/sh
# git's askpass for the mirror fetch. The token is read from the file the engine
# names, so it is never in the environment, the arguments or the remote URL.
case "$1" in
  Username*) echo x-access-token ;;
  Password*) exec cat -- "${WHEEL_GIT_TOKEN_FILE:?}" ;;
  *) exit 1 ;;
esac
