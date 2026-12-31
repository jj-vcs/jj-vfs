#!/usr/bin/env bash
# Tests ci/fuse-mounts.sh against a mount table of its own
# (FUSE_MOUNTS_TABLE), with a fusermount3 that only records what it is asked
# to unmount.
#
#   ci/fuse-mounts-test.sh
set -euo pipefail
export LC_ALL=C

script=$(cd "$(dirname "$0")" && pwd)/fuse-mounts.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cat >"$work/bin/fusermount3" <<'FAKE'
#!/usr/bin/env bash
# The script must pass the mountpoint as one argument, after -u -z.
if [[ $# != 3 || $1 != -u || $2 != -z ]]; then
  printf 'bad fusermount3 call (%d args): %s\n' "$#" "$*" >>"$FUSE_MOUNTS_TEST_UNMOUNTED"
  exit 2
fi
printf '%s\n' "$3" >>"$FUSE_MOUNTS_TEST_UNMOUNTED"
FAKE
chmod +x "$work/bin/fusermount3"
export PATH="$work/bin:$PATH"
export FUSE_MOUNTS_TEST_UNMOUNTED=$work/unmounted

failures=0
# check NAME DIR EXPECTED_STATUS EXPECTED_UNMOUNTS: runs the script on DIR
# with the table in $work/mounts, and compares its exit status and the
# mountpoints it unmounted (one per line, in order) with the expected ones.
check() {
  local name=$1 dir=$2 want_status=$3 want_unmounted=$4 status=0
  : >"$FUSE_MOUNTS_TEST_UNMOUNTED"
  FUSE_MOUNTS_TABLE=$work/mounts "$script" "$dir" >"$work/out" 2>&1 || status=$?
  local unmounted
  unmounted=$(<"$FUSE_MOUNTS_TEST_UNMOUNTED")
  if [[ $status != "$want_status" || $unmounted != "$want_unmounted" ]]; then
    echo "FAIL: $name: exit $status (want $want_status), unmounted:"
    printf '%s\n' "$unmounted"
    echo "want:"
    printf '%s\n' "$want_unmounted"
    sed 's/^/  | /' "$work/out"
    failures=$((failures + 1))
  else
    echo "ok: $name"
  fi
}

# A mount table as /proc/mounts writes it: a space in a mountpoint is \040,
# a backslash \134.
cat >"$work/mounts" <<'TABLE'
proc /proc proc rw 0 0
fusectl /sys/fs/fuse/connections fusectl rw 0 0
jjfsd /tmp/fuse-tests.abc/ws1 fuse.jjfsd rw 0 0
jjfsd /tmp/fuse-tests.abc/with\040space fuse.jjfsd rw 0 0
jjfsd /tmp/fuse-tests.abc/back\134slash fuse rw 0 0
blk /tmp/fuse-tests.abc/blk fuseblk rw 0 0
tmpfs /tmp/fuse-tests.abc/tmpfs tmpfs rw 0 0
jjfsd /tmp/fuse-tests.abcd/neighbour fuse.jjfsd rw 0 0
jjfsd /tmp/fuse-tests.abc fuse.jjfsd rw 0 0
jjfsd /home/me/own\040mount fuse.sshfs rw 0 0
jjfsd /tmp/dir\040with\040space/ws fuse.jjfsd rw 0 0
TABLE

# Sorted by their escaped form, as the script reads them.
check "the FUSE mounts under the directory, and the directory itself" \
  /tmp/fuse-tests.abc 1 "/tmp/fuse-tests.abc
/tmp/fuse-tests.abc/back\\slash
/tmp/fuse-tests.abc/blk
/tmp/fuse-tests.abc/with space
/tmp/fuse-tests.abc/ws1"
check "a trailing slash on the directory" /tmp/fuse-tests.abc/ 1 "/tmp/fuse-tests.abc
/tmp/fuse-tests.abc/back\\slash
/tmp/fuse-tests.abc/blk
/tmp/fuse-tests.abc/with space
/tmp/fuse-tests.abc/ws1"
check "a neighbouring directory with the same prefix" /tmp/fuse-tests.abcd 1 \
  "/tmp/fuse-tests.abcd/neighbour"
check "a directory with a space in its name" "/tmp/dir with space" 1 \
  "/tmp/dir with space/ws"
check "no FUSE mount: tmpfs and fusectl don't count" /sys 0 ""
check "a directory with no mount" /tmp/none 0 ""
check "a relative directory" tmp 2 ""

if ((failures)); then
  echo "$failures check(s) failed"
  exit 1
fi
