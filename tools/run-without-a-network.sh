#!/bin/sh
# run-without-a-network.sh <program> [<argument>...]: runs a program on Linux inside a network
# namespace that holds its own loopback and nothing else, so it reaches no other device and no other
# device reaches it. Nextest starts Remote Control's tests through it (`.config/nextest.toml`).
# It needs no privilege: the first namespace is entered as its root only to bring the loopback up,
# and a second one maps that root back to the caller's own user and group before the program starts.
# A missing `unshare` or `ip`, or a kernel that refuses the namespace, fails the run; the program
# never starts on the open network.
set -eu
# shellcheck disable=SC2016 # The inner shell expands its own arguments.
exec unshare --user --map-root-user --net -- sh -c '
  set -eu
  ip link set lo up
  user=$1 group=$2
  shift 2
  exec unshare --user --map-user="$user" --map-group="$group" -- "$@"
' sh "$(id -u)" "$(id -g)" "$@"
