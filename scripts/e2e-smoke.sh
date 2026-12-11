#!/usr/bin/env bash
# Copyright 2026 Google LLC
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
# https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# End-to-end smoke test: the real jjfsd, the real jj-daemon and the jj fork's
# CLI, on a local backing repository. Linux with FUSE (fuse3) only.
#
# Usage:
#   JJ_DAEMON_BIN=/path/to/jj-daemon scripts/e2e-smoke.sh
#
# Binaries:
#   JJ_DAEMON_BIN  jj-daemon from the jj fork (required, or JJ_FORK_DIR).
#   JJ_BIN         the fork's jj; default: the jj next to JJ_DAEMON_BIN.
#   JJ_FORK_DIR    a checkout of the jj fork: builds jj and jj-daemon there
#                  when JJ_DAEMON_BIN is unset.
#   JJFSD_BIN      jjfsd; default: built here with `cargo build -p jjfsd`.
# Options:
#   KEEP=1         keep the work directory (logs, backing repository); it is
#                  also kept whenever the script exits non-zero.
# Needs: jq, fusermount3 and a usable /dev/fuse.
#
# It creates a backing repository with a fixture, starts jj-daemon, registers
# a VFS workspace, starts jjfsd on it, runs the checks, and always tears down:
# jjfsd and jj-daemon are stopped, the mount is unmounted. Every check prints
# PASS or FAIL; the exit status is 1 if any check failed.

set -uo pipefail
# $EPOCHREALTIME uses the locale's decimal separator; the time arithmetic needs ".".
export LC_ALL=C

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
REPOSITORY_ID=smoke
WORKSPACE_NAME=ws
MANY=1500

die() {
  echo "e2e-smoke: $*" >&2
  exit 2
}

# --- Binaries ---------------------------------------------------------------

command -v jq > /dev/null || die "jq is missing"
if [[ -z "${JJ_DAEMON_BIN:-}" ]]; then
  [[ -n "${JJ_FORK_DIR:-}" ]] || die "set JJ_DAEMON_BIN (or JJ_FORK_DIR)"
  (cd "$JJ_FORK_DIR" && cargo build -p jj-cli -p jj-daemon) || die "cannot build the jj fork"
  fork_target=$(cd "$JJ_FORK_DIR" && cargo metadata --format-version 1 --no-deps |
    jq -r .target_directory)
  JJ_DAEMON_BIN=$fork_target/debug/jj-daemon
fi
JJ_BIN=${JJ_BIN:-$(dirname "$JJ_DAEMON_BIN")/jj}
if [[ -z "${JJFSD_BIN:-}" ]]; then
  (cd "$REPO_ROOT" && cargo build -p jjfsd) || die "cannot build jjfsd"
  target=$(cd "$REPO_ROOT" && cargo metadata --format-version 1 --no-deps |
    jq -r .target_directory)
  JJFSD_BIN=$target/debug/jjfsd
fi
for binary in "$JJ_DAEMON_BIN" "$JJ_BIN" "$JJFSD_BIN"; do
  [[ -x "$binary" ]] || die "$binary is not an executable"
done
command -v fusermount3 > /dev/null || die "fusermount3 is missing"
[[ -w /dev/fuse ]] || die "/dev/fuse is not usable"

# --- Work directory and environment ------------------------------------------

# Short, so the socket path fits in sun_path.
WORK=$(mktemp -d /tmp/jjvfs-smoke.XXXXXX)
BACKING=$WORK/backing
MOUNT=$WORK/mount
FIXTURE=$WORK/fixture
SOCKET=$WORK/run/daemon.sock
REGISTRY=$WORK/registry.toml
LOGS=$WORK/logs
mkdir -p "$WORK/home/state" "$LOGS" "$FIXTURE"

export HOME=$WORK/home
export XDG_STATE_HOME=$WORK/home/state
export XDG_CONFIG_HOME=$WORK/home/config
export XDG_RUNTIME_DIR=$WORK/home/run
export JJ_CONFIG=$WORK/home/config.toml
unset JJ_USER JJ_EMAIL NO_COLOR
cat > "$JJ_CONFIG" << 'EOF'
user.name = "Smoke Test"
user.email = "smoke@example.com"
snapshot.max-new-file-size = "64MiB"
ui.color = "never"
ui.paginate = "never"
EOF
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

DAEMON_PID=
JJFSD_PID=
PASSED=0
FAILED=0
FAILURES=()
KNOWN=()

teardown() {
  # The exit status: 2 from die, 130 on SIGINT, 1 when a check failed.
  local status=$?
  set +e
  if [[ -n "$JJFSD_PID" ]] && kill -0 "$JJFSD_PID" 2> /dev/null; then
    kill -TERM "$JJFSD_PID"
    for _ in $(seq 50); do
      kill -0 "$JJFSD_PID" 2> /dev/null || break
      sleep 0.1
    done
    kill -KILL "$JJFSD_PID" 2> /dev/null
  fi
  if mountpoint -q "$MOUNT" 2> /dev/null || grep -q " $MOUNT " /proc/self/mountinfo; then
    fusermount3 -u "$MOUNT" 2> /dev/null || fusermount3 -uz "$MOUNT"
  fi
  if [[ -n "$DAEMON_PID" ]] && kill -0 "$DAEMON_PID" 2> /dev/null; then
    kill -TERM "$DAEMON_PID"
    for _ in $(seq 50); do
      kill -0 "$DAEMON_PID" 2> /dev/null || break
      sleep 0.1
    done
    kill -KILL "$DAEMON_PID" 2> /dev/null
  fi
  if [[ "${KEEP:-0}" == 1 || $status -ne 0 ]]; then
    echo "e2e-smoke: work directory kept: $WORK"
  else
    rm -rf "$WORK"
  fi
}
trap teardown EXIT
trap 'exit 130' INT TERM

pass() {
  PASSED=$((PASSED + 1))
  echo "PASS  $1"
}

fail() {
  FAILED=$((FAILED + 1))
  FAILURES+=("$1")
  echo "FAIL  $1${2:+: $2}"
}

# A known gap: reported, not counted as a failure.
known() {
  KNOWN+=("$1")
  echo "KNOWN $1"
}

# check NAME COMMAND...: PASS if the command succeeds.
check() {
  local name=$1
  shift
  local output
  if output=$("$@" 2>&1); then
    pass "$name"
  else
    fail "$name" "$(echo "$output" | tail -n 5)"
  fi
}

# Runs the fork's jj in the mount.
jjm() {
  (cd "$MOUNT" && "$JJ_BIN" "$@")
}

# Snapshot operations in the operation log so far.
snapshot_ops() {
  jjm op log --no-graph -T 'description ++ "\n"' | grep -c '^snapshot working copy' || true
}

# One line per path below DIR (without .jj): type, executable bit, size and
# content hash, or link target. Directories without files are not in jj trees,
# so they are listed only as the parents of what they hold.
manifest() {
  (
    cd "$1" || exit 1
    find . -path ./.jj -prune -o \( -type f -o -type l \) -print | LC_ALL=C sort |
      while IFS= read -r path; do
        if [[ -L "$path" ]]; then
          echo "$path link $(readlink "$path")"
        else
          local x=-
          [[ -x "$path" ]] && x=x
          echo "$path file $x $(stat -c %s "$path") $(sha1sum < "$path" | cut -c1-40)"
        fi
      done
  )
}

wait_for() {
  local what=$1 seconds=$2
  shift 2
  local deadline=$((SECONDS + seconds))
  until "$@"; do
    ((SECONDS < deadline)) || return 1
    sleep 0.1
  done
  [[ -n "$what" ]]
}

# Whether anything is mounted on $MOUNT, by the kernel's mount table: also
# a dead FUSE mount, whose stat fails with ENOTCONN (mountpoint -q stats it
# and says "not a mount point" then). The mount point is field 5 of
# mountinfo; $MOUNT is mktemp's, so it has no characters mountinfo escapes.
is_mounted() {
  grep -q " $MOUNT " /proc/self/mountinfo
}

# Stops process $1: SIGTERM, then SIGKILL if it is still running 5 s later.
stop_process() {
  local pid=$1
  kill -0 "$pid" 2> /dev/null || return 0
  kill -TERM "$pid"
  for _ in $(seq 50); do
    kill -0 "$pid" 2> /dev/null || break
    sleep 0.1
  done
  kill -KILL "$pid" 2> /dev/null
  wait "$pid" 2> /dev/null
  return 0
}

# Whether jj status runs in the mount: jjfsd attaches its Control stream
# after mounting, and again after jj-daemon restarts.
jj_ready() {
  (cd "$MOUNT" && "$JJ_BIN" status > /dev/null 2>&1)
}

start_daemon() {
  # A killed jj-daemon leaves its socket behind: wait for the new one.
  rm -f "$SOCKET"
  "$JJ_DAEMON_BIN" serve --socket "$SOCKET" --registry "$REGISTRY" >> "$LOGS/jj-daemon.log" 2>&1 &
  DAEMON_PID=$!
  wait_for "jj-daemon socket" 30 test -S "$SOCKET" || die "jj-daemon did not start; see $LOGS/jj-daemon.log"
}

# Starts jjfsd on an unmounted, empty mount point and waits until jj works in
# the mount. Fails (status 1) if it does not.
start_jjfsd() {
  if [[ -n "$JJFSD_PID" ]]; then stop_process "$JJFSD_PID"; fi
  JJFSD_PID=
  if is_mounted; then fusermount3 -u "$MOUNT" || fusermount3 -uz "$MOUNT"; fi
  RUST_LOG=${RUST_LOG:-jjfsd=info} "$JJFSD_BIN" --daemon-socket "$SOCKET" \
    --workspace "$REPOSITORY_ID/$WORKSPACE_NAME" --mount "$MOUNT" \
    --state-dir "$WORK/jjfsd-state" >> "$LOGS/jjfsd.log" 2>&1 &
  JJFSD_PID=$!
  wait_for "jjfsd mount" 30 test -e "$MOUNT/.jj/working_copy/type" && wait_for "jj in the mount" 30 jj_ready
}

# --- Fixture and setup -------------------------------------------------------

echo "e2e-smoke: work directory $WORK"
echo "e2e-smoke: jj-daemon $JJ_DAEMON_BIN"
echo "e2e-smoke: jj        $JJ_BIN"
echo "e2e-smoke: jjfsd     $JJFSD_BIN"

make_fixture() {
  local root=$1
  mkdir -p "$root/src/nested/deeper" "$root/bin" "$root/docs" "$root/many" "$root/olddir"
  printf 'hello from the smoke fixture\n' > "$root/README.md"
  printf 'pub fn answer() -> u32 {\n    42\n}\n' > "$root/src/lib.rs"
  printf 'deep\n' > "$root/src/nested/deeper/deep.txt"
  printf '#!/bin/sh\necho run\n' > "$root/bin/run.sh"
  chmod 755 "$root/bin/run.sh"
  printf 'guide\n' > "$root/docs/guide.md"
  printf 'old\n' > "$root/olddir/old.txt"
  ln -s README.md "$root/link-to-readme"
  ln -s ../bin/run.sh "$root/src/run-link"
  # A 10 MiB file of non-repeating content.
  head -c $((10 * 1024 * 1024)) /dev/urandom > "$root/big.bin"
  for i in $(seq -w 1 $MANY); do
    printf '%s\n' "$i" > "$root/many/entry-$i.txt"
  done
}

make_fixture "$FIXTURE"
"$JJ_BIN" git init --no-colocate "$BACKING" > /dev/null 2>&1 || die "jj git init failed"
cp -a "$FIXTURE/." "$BACKING/"
(cd "$BACKING" && "$JJ_BIN" commit -m "smoke fixture" > /dev/null 2>&1) || die "jj commit failed"
FIXTURE_COMMIT=$(cd "$BACKING" && "$JJ_BIN" log -r @- --no-graph -T commit_id)
"$JJ_DAEMON_BIN" workspace add-vfs --repository-id "$REPOSITORY_ID" \
  --workspace-name "$WORKSPACE_NAME" --mount "$MOUNT" --backing "$BACKING" \
  --registry "$REGISTRY" >> "$LOGS/add-vfs.log" 2>&1 || die "workspace add-vfs failed"
start_daemon
start_jjfsd || die "jjfsd did not mount, or jj does not work in it; see $LOGS/jjfsd.log"
manifest "$FIXTURE" > "$WORK/fixture.manifest"

# --- Read a workspace --------------------------------------------------------

check "the mount is in the kernel's mount table" is_mounted
check "the mount serves the .jj marker" \
  test "$(cat "$MOUNT/.jj/working_copy/type")" = jj_daemon
check "ls of the root matches the fixture" \
  diff <(cd "$FIXTURE" && ls -A | LC_ALL=C sort) <(cd "$MOUNT" && ls -A | grep -vx .jj | LC_ALL=C sort)
check "cat README.md" test "$(cat "$MOUNT/README.md")" = "hello from the smoke fixture"
check "stat size of src/lib.rs" test "$(stat -c %s "$MOUNT/src/lib.rs")" = "$(stat -c %s "$FIXTURE/src/lib.rs")"
check "bin/run.sh is executable" test -x "$MOUNT/bin/run.sh"
check "README.md is not executable" test ! -x "$MOUNT/README.md"
check "run bin/run.sh" test "$("$MOUNT/bin/run.sh")" = run
check "symlink target" test "$(readlink "$MOUNT/link-to-readme")" = README.md
check "read through a symlink" test "$(cat "$MOUNT/src/run-link" | tail -n 1)" = "echo run"
start=$SECONDS
check "10 MiB file content" cmp "$FIXTURE/big.bin" "$MOUNT/big.bin"
echo "      (cold read of 10 MiB: $((SECONDS - start)) s)"
start=$SECONDS
check "large directory lists $MANY entries" test "$(ls "$MOUNT/many" | wc -l)" = "$MANY"
echo "      (listing of $MANY entries: $((SECONDS - start)) s)"
check "every path, mode bit, size and hash matches the fixture" \
  diff "$WORK/fixture.manifest" <(manifest "$MOUNT")
check "jj log in the mount" jjm log -r @- --no-graph -T description
check "jj file show of the 10 MiB file" bash -c "cd '$MOUNT' && '$JJ_BIN' file show -r @ big.bin | cmp - '$FIXTURE/big.bin'"
check "jj status on a clean mount" bash -c "cd '$MOUNT' && '$JJ_BIN' status | grep -q 'The working copy has no changes'"

# --- Edits are snapshotted ---------------------------------------------------

printf 'pub fn answer() -> u32 {\n    43\n}\n' > "$MOUNT/src/lib.rs"
status=$(jjm status 2>&1)
check "edit shows in jj status" grep -q '^M src/lib.rs' <<< "$status"
check "jj file show sees the edit" bash -c "cd '$MOUNT' && '$JJ_BIN' file show -r @ src/lib.rs | grep -q 43"

# create, delete, rename, mkdir, rmdir, chmod, symlink
printf 'created\n' > "$MOUNT/created.txt"
rm "$MOUNT/docs/guide.md"
mv "$MOUNT/README.md" "$MOUNT/README.txt"
mkdir -p "$MOUNT/newdir/sub"
printf 'in a new directory\n' > "$MOUNT/newdir/sub/file.txt"
rm "$MOUNT/olddir/old.txt"
rmdir "$MOUNT/olddir"
chmod +x "$MOUNT/src/lib.rs"
ln -s src/lib.rs "$MOUNT/new-link"
mv "$MOUNT/src/nested" "$MOUNT/src/moved"
status=$(jjm status 2>&1)
echo "$status" > "$LOGS/status-after-mutations.txt"
check "create shows in jj status" grep -q '^A created.txt' <<< "$status"
check "delete shows in jj status" grep -q '^D docs/guide.md' <<< "$status"
check "rename shows in jj status" grep -Eq '^(R .*README.*|A README.txt)' <<< "$status"
check "file in a new directory shows in jj status" grep -q '^A newdir/sub/file.txt' <<< "$status"
check "rmdir shows in jj status" grep -q '^D olddir/old.txt' <<< "$status"
check "symlink shows in jj status" grep -q '^A new-link' <<< "$status"
check "directory rename shows in jj status" grep -Eq '^(R .*moved.*|A src/moved/deeper/deep.txt)' <<< "$status"
check "the mount keeps the changes after the snapshot" test "$(cat "$MOUNT/created.txt")" = created
check "chmod survives the snapshot" test -x "$MOUNT/src/lib.rs"
check "no empty directory stays in the tree" bash -c "cd '$MOUNT' && ! '$JJ_BIN' file list 2>/dev/null | grep -q '^olddir'"

# Commit the changes, leave, and come back: the tree jj recorded is what the
# mount showed, chmod and symlinks included.
manifest "$MOUNT" > "$WORK/changed.manifest"
check "jj describe" jjm describe -m "smoke changes"
CHANGED_COMMIT=$(jjm log -r @ --no-graph -T commit_id)
check "jj new" jjm new
check "jj new on the fixture commit" jjm new "$FIXTURE_COMMIT"
check "the mount shows the fixture again" diff "$WORK/fixture.manifest" <(manifest "$MOUNT")
check "jj new on the changed commit" jjm new "$CHANGED_COMMIT"
check "the mount shows the recorded changes (chmod, symlinks, renames)" \
  diff "$WORK/changed.manifest" <(manifest "$MOUNT")

# --- Editor saves --------------------------------------------------------------

# An editor save: a temporary file written and fsynced (dd conv=fsync), renamed
# over the original, then the directory fsynced (sync on a directory).
printf "pub fn answer() -> u32 {\n    44\n}\n" |
  dd of="$MOUNT/src/.lib.rs.swp" conv=fsync status=none
mv -f "$MOUNT/src/.lib.rs.swp" "$MOUNT/src/lib.rs"
sync "$MOUNT/src"
check "editor save: content after rename over" grep -q 44 "$MOUNT/src/lib.rs"
status=$(jjm status 2>&1)
check "editor save shows in jj status" grep -q '^M src/lib.rs' <<< "$status"
check "editor save leaves no temporary file" bash -c "! grep -q swp <<< '$status'"
check "editor save recorded" bash -c "cd '$MOUNT' && '$JJ_BIN' file show -r @ src/lib.rs | grep -q 44"

# --- Throttling --------------------------------------------------------------

# jj-daemon snapshots on WorkspaceDirty at most once per 2 s. The bound below
# follows from the time the saves actually took, so a slow machine does not
# fail the check: one snapshot at once, then one per started 2 s, plus one
# for the last save. The fixed waits only let earlier snapshots settle (3 s)
# and show that nothing more comes (5 s, for the unchanged save).
sleep 3
before=$(snapshot_ops)
started=$EPOCHREALTIME
for i in $(seq 1 30); do
  printf 'save %s\n' "$i" > "$MOUNT/throttled.txt"
  sleep 0.05
done
elapsed_ms=$(((${EPOCHREALTIME/./} - ${started/./}) / 1000))
# --ignore-working-copy: what the background snapshots recorded, without
# snapshotting now.
check "the background snapshots record the last rapid save" \
  wait_for "last save" 15 bash -c "cd '$MOUNT' && '$JJ_BIN' file show --ignore-working-copy -r @ throttled.txt 2> /dev/null | grep -qx 'save 30'"
after=$(snapshot_ops)
made=$((after - before))
bound=$((elapsed_ms / 2000 + 2))
echo "      (30 saves in $elapsed_ms ms made $made snapshot operations; at most $bound allowed)"
check "rapid saves are throttled" test "$made" -ge 1 -a "$made" -le "$bound"
sleep 3
before=$(snapshot_ops)
cat "$MOUNT/throttled.txt" > "$WORK/same.txt"
cat "$WORK/same.txt" > "$MOUNT/throttled.txt"
sleep 5
after=$(snapshot_ops)
check "an unchanged save makes no snapshot" test "$after" = "$before"

# --- jj describe, new, log, edit -----------------------------------------------

check "jj describe -m" jjm describe -m "described in the mount"
check "jj log shows the description" \
  test "$(jjm log -r @ --no-graph -T description)" = "described in the mount"
check "jj new -m" jjm new -m "child"
check "jj log shows parent and child" \
  test "$(jjm log -r '@ | @-' --no-graph -T 'description.first_line() ++ "\n"' | tr '\n' '|')" = "child|described in the mount|"
check "jj op log" jjm op log --limit 3
if output=$(jjm edit "$FIXTURE_COMMIT" 2>&1); then
  pass "jj edit on the fixture commit"
  check "jj edit updates the mount" diff "$WORK/fixture.manifest" <(manifest "$MOUNT")
elif grep -q "not supported in jj-daemon workspaces yet" <<< "$output"; then
  known "jj edit is not supported in jj-daemon workspaces yet (see jj-daemon's README)"
else
  fail "jj edit on the fixture commit" "$output"
fi

# --- jj-daemon unavailable -----------------------------------------------------

# The changed commit has newdir/sub, which the fixture lacks: the checkout
# makes it a directory nobody has read yet.
jjm new "$CHANGED_COMMIT" > /dev/null 2>&1
cat "$MOUNT/README.txt" > /dev/null
UNREAD_DIR=$MOUNT/newdir/sub
kill -KILL "$DAEMON_PID"
wait "$DAEMON_PID" 2> /dev/null
DAEMON_PID=
check "with jj-daemon down: a cached file still reads" test "$(cat "$MOUNT/README.txt")" = "hello from the smoke fixture"
timeout 30 ls "$UNREAD_DIR" > /dev/null 2> "$LOGS/ls-daemon-down.txt"
code=$?
echo "      (ls of a directory with jj-daemon down: exit $code $(head -c 200 "$LOGS/ls-daemon-down.txt"))"
check "with jj-daemon down: ls does not hang" test "$code" != 124
check "with jj-daemon down: ls of an unread directory fails with EIO" grep -q "Input/output error" "$LOGS/ls-daemon-down.txt"
check "with jj-daemon down: jj fails with a hint" bash -c "cd '$MOUNT' && ! '$JJ_BIN' status 2> '$LOGS/status-daemon-down.txt'"
echo "      ($(head -n 2 "$LOGS/status-daemon-down.txt" | tr '\n' ' '))"
printf 'written while jj-daemon is down\n' > "$MOUNT/offline.txt"
check "with jj-daemon down: writes still work" test -f "$MOUNT/offline.txt"
sleep 2
check "jjfsd is still running 2 s after jj-daemon died" kill -0 "$JJFSD_PID"
start_daemon
# jjfsd reconnects with a backoff, and retries a failed read after a pause.
check "after the restart: jj works again" wait_for "jj in the mount" 30 jj_ready
check "jjfsd is still running after jj-daemon restarted" kill -0 "$JJFSD_PID"
status=$(jjm status 2>&1)
check "after the restart: jj status sees the offline write" grep -q '^A offline.txt' <<< "$status"
check "after the restart: reads work" test "$(cat "$MOUNT/README.txt")" = "hello from the smoke fixture"
check "after the restart: a directory first opened during the outage lists" \
  wait_for "listing" 10 bash -c "test \"\$(ls '$UNREAD_DIR' 2> /dev/null)\" = file.txt"
check "after the restart: a file in it reads" test "$(cat "$UNREAD_DIR/file.txt")" = "in a new directory"

# jj-daemon away for 35 s, longer than any reconnect backoff: the mount
# stays, writes made before and during the outage survive, and jj sees them
# once jj-daemon is back.
printf 'written before a long outage\n' > "$MOUNT/long-outage-before.txt"
kill -KILL "$DAEMON_PID"
wait "$DAEMON_PID" 2> /dev/null
DAEMON_PID=
sleep 35
check "jjfsd is still running 35 s after jj-daemon died" kill -0 "$JJFSD_PID"
check "the mount is still mounted 35 s after jj-daemon died" is_mounted
printf 'written 35 s into the outage\n' > "$MOUNT/long-outage-after.txt"
check "35 s into the outage: writes still work" test -f "$MOUNT/long-outage-after.txt"
check "35 s into the outage: earlier writes still read" \
  test "$(cat "$MOUNT/long-outage-before.txt")" = "written before a long outage"
start_daemon
check "after the long outage: jj works again" wait_for "jj in the mount" 30 jj_ready
status=$(jjm status 2>&1)
check "after the long outage: jj status sees both writes" \
  bash -c "grep -q '^A long-outage-before.txt' <<< \"\$1\" && grep -q '^A long-outage-after.txt' <<< \"\$1\"" _ "$status"

# SIGTERM still ends jjfsd and unmounts.
kill -TERM "$JJFSD_PID"
if wait_for "jjfsd exit" 30 bash -c "! kill -0 $JJFSD_PID 2>/dev/null"; then
  pass "jjfsd exits on SIGTERM"
  wait "$JJFSD_PID" 2> /dev/null
  JJFSD_PID=
  check "jjfsd unmounted on exit" bash -c "! grep -q ' $MOUNT ' /proc/self/mountinfo"
else
  fail "jjfsd exits on SIGTERM" "still running after 30 s"
fi
# It comes back on the same state directory.
# Not through check: that runs in a subshell, which would lose JJFSD_PID.
if start_jjfsd; then
  pass "after restarting jjfsd: the mount serves @ and jj works in it"
else
  fail "after restarting jjfsd: the mount serves @ and jj works in it" "see $LOGS/jjfsd.log"
fi

# --- Summary -------------------------------------------------------------------

echo
echo "e2e-smoke: $PASSED passed, $FAILED failed, ${#KNOWN[@]} known gaps"
for gap in "${KNOWN[@]}"; do
  echo "  known gap: $gap"
done
for failure in "${FAILURES[@]}"; do
  echo "  failed: $failure"
done
[[ $FAILED -eq 0 ]]
