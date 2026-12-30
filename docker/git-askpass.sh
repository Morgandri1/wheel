#!/bin/sh
# git's askpass for the mirror fetch. The token is read from the file the engine
# names, so it is never in the environment, the arguments or the remote URL.
# It answers only for the host the engine checked, which git names in the prompt.
host="${WHEEL_ASKPASS_HOST:?}"
case "$1" in
  "Username for 'https://$host': ") echo x-access-token ;;
  "Password for 'https://x-access-token@$host': ") exec cat -- "${WHEEL_ASKPASS_FILE:?}" ;;
  *) exit 1 ;;
esac
