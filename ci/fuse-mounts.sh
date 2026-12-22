#!/usr/bin/env bash
# Fails a CI job whose tests left a FUSE mount behind.
#
#   ci/fuse-mounts.sh record FILE   writes the FUSE mounts there are now
#   ci/fuse-mounts.sh check FILE    fails if there is a FUSE mount that FILE
#                                   does not list, and unmounts it
#
# A test that mounts must unmount when it ends, also when it fails. A mount
# that outlives its test stays in the mount table after the test process
# exits: its mountpoint answers "Transport endpoint is not connected", and on
# a machine that runs the tests again (a developer's or a self-hosted runner)
# such mounts pile up. The tests pass all the same, so only this check sees
# them.
#
# Only mounts under the temporary directories count (/tmp, $TMPDIR and
# $RUNNER_TEMP), where the tests make theirs: a mount made elsewhere while the
# tests ran, such as a developer's own jjfsd, sshfs or desktop portal, is left
# alone.
set -euo pipefail

# The table to read; a test of this script can name another.
table=${FUSE_MOUNTS_TABLE:-/proc/mounts}

# The mountpoints of the FUSE file systems under the temporary directories:
# type fuse, fuse.<name> or fuseblk, but not fusectl, the control file system
# at /sys/fs/fuse/connections. A mountpoint stays escaped as in /proc/mounts
# (a space is \040).
mounts() {
  awk -v dirs="/tmp ${TMPDIR:-} ${RUNNER_TEMP:-}" '
    BEGIN { n = split(dirs, dir, " ") }
    $3 ~ /^fuse(\.|blk$|$)/ {
      for (i = 1; i <= n; i++) {
        d = dir[i]; sub(/\/+$/, "", d)
        if (d != "" && index($2 "/", d "/") == 1) { print $2; next }
      }
    }' "$table" | sort -u
}

# The mountpoint that /proc/mounts escapes as $1: \NNN is the octal code of a
# byte. `printf %b` reads octal only after \0, so each backslash gets a 0
# first; else "\0401" (a space, then 1) would read as \x01.
unescape() {
  printf '%b' "${1//\\/\\0}"
}

usage() {
  echo "usage: $0 record|check FILE" >&2
  exit 2
}

[[ $# == 2 ]] || usage
file=$2
case $1 in
  record)
    mounts >"$file"
    ;;
  check)
    left=$(mounts | comm -13 "$file" -)
    if [[ -z $left ]]; then
      echo "No FUSE mount was left behind."
      exit 0
    fi
    while IFS= read -r escaped; do
      mountpoint=$(unescape "$escaped")
      echo "::error::a test left the FUSE mount $mountpoint behind"
      # Lazy, so a busy mount goes too: the runner may run more jobs.
      fusermount3 -u -z "$mountpoint" ||
        echo "::warning::could not unmount $mountpoint"
    done <<<"$left"
    exit 1
    ;;
  *)
    usage
    ;;
esac
