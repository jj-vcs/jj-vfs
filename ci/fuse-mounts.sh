#!/usr/bin/env bash
# Fails a CI job whose tests left a FUSE mount behind.
#
#   ci/fuse-mounts.sh DIR   fails if there is a FUSE mount under DIR, and
#                           unmounts it
#
# CI gives the tests a fresh temporary directory (TMPDIR), where they make
# their mounts, and runs this on it afterwards. A test that mounts must
# unmount when it ends, also when it fails. A mount that outlives its test
# stays in the mount table after the test process exits: its mountpoint
# answers "Transport endpoint is not connected", and on a machine that runs
# the tests again (a developer's or a self-hosted runner) such mounts pile up.
# The tests pass all the same, so only this check sees them.
#
# Only mounts under DIR count, so a mount the tests didn't make, such as a
# developer's own jjfsd, sshfs or desktop portal, is never touched.
set -euo pipefail
# `sort` compares bytes, whatever the locale.
export LC_ALL=C

# The table to read; a test of this script can name another.
table=${FUSE_MOUNTS_TABLE:-/proc/mounts}

# $1 escaped as /proc/mounts escapes a mountpoint: a backslash, space, tab or
# newline is \NNN, its octal code.
escape() {
  local path=${1//\\/\\134}
  path=${path// /\\040}
  path=${path//$'\t'/\\011}
  printf '%s' "${path//$'\n'/\\012}"
}

# The mountpoints of the FUSE file systems under $1: type fuse, fuse.<name>
# or fuseblk, but not fusectl, the control file system at
# /sys/fs/fuse/connections. A mountpoint stays escaped as in /proc/mounts (a
# space is \040). The directory goes to awk through the environment, which,
# unlike -v, doesn't read escapes in it.
mounts() {
  FUSE_MOUNTS_DIR=$(escape "$1") awk '
    BEGIN { dir = ENVIRON["FUSE_MOUNTS_DIR"]; sub(/\/+$/, "", dir) }
    $3 ~ /^fuse(\.|blk$|$)/ && index($2 "/", dir "/") == 1 { print $2 }
  ' "$table" | sort -u
}

# The mountpoint that /proc/mounts escapes as $1: \NNN is the octal code of a
# byte. `printf %b` reads octal only after \0, so each backslash gets a 0
# first; else "\0401" (a space, then 1) would read as \x01.
unescape() {
  printf '%b' "${1//\\/\\0}"
}

if [[ $# != 1 || $1 != /* ]]; then
  echo "usage: $0 DIR (an absolute path)" >&2
  exit 2
fi
left=$(mounts "$1")
if [[ -z $left ]]; then
  echo "No FUSE mount was left behind."
  exit 0
fi
while IFS= read -r escaped; do
  mountpoint=$(unescape "$escaped")
  echo "::error::a test left the FUSE mount $mountpoint behind"
  # Lazy, so a busy mount goes too: the runner may run more jobs. Best
  # effort: the job fails either way.
  fusermount3 -u -z "$mountpoint" ||
    echo "::warning::could not unmount $mountpoint"
done <<<"$left"
exit 1
