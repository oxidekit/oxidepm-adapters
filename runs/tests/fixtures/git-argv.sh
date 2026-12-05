#!/bin/sh
[ "$GIT_OPTIONAL_LOCKS" = 0 ] && [ "$GIT_CONFIG_GLOBAL" = /dev/null ] &&
[ "${GIT_ALLOW_PROTOCOL-unset}" = "" ] && [ "$GIT_NO_LAZY_FETCH" = 1 ] || exit 1
[ "$(pwd -P)" = "$HOME" ] || exit 1
printf '%s\0' "$@"
