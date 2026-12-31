# jjfsd

jjfsd serves one jj workspace as a Linux FUSE mount. It reads and writes
content through jj-daemon over the `jjfsd.v1alpha` protocol
([crates/jjfsd-proto](../jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto)) and
opens no repository: it links `jj_lib` only for the `.gitignore` matcher, and
reports its version in errors. jj-daemon owns the repository, the operation log
and the commits; jjfsd owns the mount, the inodes and the writes not yet
snapshotted.

Status: under development. Everything here may still change.

## Command Line

```text
jjfsd --daemon-socket <path> --workspace <repository_id>/<workspace_name> \
      --mount <dir> [--state-dir <dir>] [--shutdown-wait <seconds>] \
      [--fuse-threads <n>] [--read-only] [--no-passthrough]
```

* `--daemon-socket`: jj-daemon's Unix socket. jjfsd connects, calls `Hello`,
  and exits if the protocol's major version differs. It trusts only this
  user's jj-daemon: the socket's directory (symlinks resolved) must belong to
  this user with mode 0700, as jj-daemon creates it, and the process on the
  other end must run as this user. Otherwise it refuses the connection.
* `--workspace`: the workspace to serve, as jj-daemon registered it. Exactly
  one `/` separates the repository id from the workspace name.
* `--mount`: an existing, empty directory to mount on.
* `--state-dir`: where jjfsd keeps the changes until they are in a commit, with
  the ignored files and the file times. The default is a directory under
  `$XDG_STATE_HOME`.
* `--shutdown-wait`: on a stop with changes no checkout has retired, how long to
  wait for jj-daemon to snapshot them and check the commit out, in seconds
  (default 5). A snapshot or checkout still running, or a snapshot answered
  whose checkout has not come yet, extends it up to three times as long. jjfsd
  says on stderr that it is waiting; a second signal ends the wait. A
  checkout can make a change of an ignored file: the new tree tracks it, or no
  longer ignores it. If no snapshot has looked since, jjfsd waits for one too,
  and the wait ends when it finds nothing. If none could tell (jj-daemon is away
  or frozen, or the rules cannot be read), jjfsd says so and exits with status
  3; the ignored files stay in place. After the wait, a snapshot is still
  answered, but the checkout that would follow it is refused, so its changes
  are left behind.
* `--fuse-threads`: threads that read FUSE requests, 1 to 64 (default 8).
  Requests that wait for jj-daemon take none of them.
* `--read-only`: serve the committed files alone. Every change is refused, and
  so is a checkout to another tree. jjfsd does not start if the state directory
  holds changes or ignored files.
* `--no-passthrough`: do not ask the kernel for FUSE passthrough. Without the
  option, jjfsd asks, and the kernel then reads and writes ignored files, such as
  build output, without jjfsd. The kernel allows that only to a jjfsd with
  `CAP_SYS_ADMIN` in the first user namespace, and with a state directory on a
  file system that is not stacked, as an overlayfs is. Otherwise jjfsd serves the
  files itself, and the log says so.
  `JJFSD_PASSTHROUGH` set to `off`, `0`, `false` or `no` in the environment does
  the same as the option. `on`, `1`, `true`, `yes`, empty or unset leave
  passthrough on. The option wins over the variable, but any other value is an
  error at startup, even with the option. With passthrough, a file that stops
  being ignored while a program has it open is in no snapshot before the last
  close. On a tmpfs, a store through a mapping changes no file time, as is usual
  there.

jjfsd runs in the foreground until SIGINT, SIGTERM, SIGHUP or SIGQUIT, an
unmount from outside, or jj-daemon refusing the workspace on the `Control`
stream (`FAILED_PRECONDITION`, exit status 1) or running another jj-lib (see
below) while no write is unsnapshotted, and unmounts when it exits. A stop exits
with status 0 when no change is left: a checkout of jj-daemon's commit has
retired each one, and the answer to it has left. It exits with status 3, after
an error that says where the bytes are, when changes are left that no checkout
has retired (also ones that jj-daemon snapshotted, if the checkout did not
follow), when that answer was lost, or when ignored files could not be checked
(see `--shutdown-wait`), also if the unmount failed or jj-daemon refused the
workspace: that error is printed too. It refuses a `--mount` directory that is
not empty, and creates the state directory with mode 0700. The file `workspace`
in there says which workspace the directory is of. jjfsd doesn't start on that
of another workspace, as its changes would end up in the wrong commits. A state
directory without that file is from an older jjfsd or from `jjfsd-legacy`, and
is taken for the workspace that is started on it first.

While jj-daemon is down or restarting, however long, the mount stays and jjfsd
keeps reconnecting, at least every 2 s. Writes, and reads of what jjfsd already
holds, keep working; anything that needs jj-daemon, such as a directory or file
not read yet, fails with EIO; and jj commands in the mount fail until jj-daemon
is back and jjfsd has attached again. If jj-daemon refuses the workspace while
writes are unsnapshotted (for example, a root it cannot reconcile), jjfsd logs
an error, keeps the mount so those files can be copied out, and asks again every
30 s. Writes not yet snapshotted live only in jjfsd's memory and state
directory. On a signal or an unmount from outside, jjfsd asks jj-daemon to
snapshot them and waits for that (`--shutdown-wait`). What no checkout has
retired when it exits, or after a crash, stays in the state directory, and the
next start shows new and edited files at their paths again, as changes. What it
can't show goes to `lost-<unix seconds>` in the state directory, from where it
can be copied back by hand. Renames and deletions of files that jj has may be
undone by such a restart: the old name shows the committed file again.

The bytes of changed and ignored files are in `overlay/data` in the state
directory, under numbers. `overlay/index` says which path each belongs to.
An `fsync` of a changed file syncs both, so it survives a crash of the machine.

An ignored file loses its place if the tree has something else there after a
restart or a checkout: a directory with its name, or a file with the name of its
directory. Its bytes go to `lost-*/overlay/`, a symlink's target too, and
`origins` in that `lost-*` directory names the path of each. The log has an
error with both.

jj-daemon's settings (the global and repository excludes files, and the jj-lib
version it is built with) arrive as the first message of every `Control` stream,
the reply to the attach. jjfsd mounts nothing until the first ones have arrived,
and exits with an error, mounting nothing, when they cannot: jj-daemon is not
reachable, sends nothing within 3 s, sends another message first, or is built
with another jj-lib version (the error names both versions). On a later attach
the new settings replace the old; if that attach fails to bring good ones while
writes are unsnapshotted, the mount stays and jjfsd tries again like after any
other failed attach (a mismatch is the exception: the mount goes read-only, see
below). Settings are never written to disk.

jj-daemon and jjfsd must run the same jj-lib: upgrade them together and restart
them together. A mismatch is an error by design, not a state jjfsd supports, and
jjfsd never loses a write because of it. At startup, jjfsd refuses to mount. On
a re-attach, it first stops taking writes (they fail with `EROFS`, and a write
already in flight finishes and counts). A mount with no unsnapshotted write then
exits and unmounts; one with unsnapshotted writes stays mounted read-only, logs
an error that names both versions, keeps its writes readable, and asks again
every 30 s, so a matching jj-daemon takes the snapshot and lifts the read-only
state.

With unsaved writes, keep them like this: first start the jj-daemon that
matches the running jjfsd (the same jj-lib version) and let it take the
snapshot; then stop jjfsd and then jj-daemon, upgrade both, and restart them
together. Stopping jjfsd before that snapshot leaves the writes in
its state directory, and the next start shows new and edited files again. With no unsaved writes, just upgrade both and
restart them together.

The write gate covers the operations that reach jjfsd as filesystem calls.
Stores into a `mmap(MAP_SHARED)` mapping of a file do not: the kernel accepts
them into its page cache without asking jjfsd. Once the mount is read-only the
kernel's later writeback of those pages fails with `EROFS` and the bytes are
dropped; only a process that calls `msync` or `fsync` sees the error.
Nor does it cover ignored files that are open with FUSE passthrough: the handles
and mappings that programs have of one go on writing to it, and nothing of that
is lost. Another open of such a file for writing fails with `EROFS`.

Limitation: one jj-daemon runs per OS user and serves all of that user's mounts,
so every mount gets the same global settings. A different `$HOME` or
`$XDG_CONFIG_HOME` under one uid (sudo with a preserved environment, environment
overrides, containers, a shell with a project-local config) is not supported
yet. A later version can carry the client's config location in the attach, so
that jj-daemon reads global settings per workspace.

The excludes are the lowest-precedence rules of the ignored-files classifier:
under every `.gitignore` on disk, chained as stock jj chains them, so a
`.gitignore` negation overrides an excludes rule and never the other way. They
are in force before the mount serves anything. Settings that arrive again, on
the same stream or a new attach, are applied in order with the requests, so the
snapshot jj-daemon asks for right behind them walks with the new rules. When
the bytes of the excludes differ, the next snapshot re-evaluates every ignored
file from the root: one that no rule ignores any more becomes a normal change
and is uploaded. A dirty file that the new rules ignore moves into the overlay
only if no snapshot reported it since the last checkout (as for any dirty
file); a reported one stays a change. Equal bytes change nothing.

A tracked file has no timestamps in the tree, so jjfsd shows the clock of its
first `stat`. It writes that time to `clean-times` in the state directory (a
small append-only file, compacted at start and capped at a million paths), so
after a restart a file whose content and executable bit are unchanged shows the
same mtime and build tools do not rebuild it. A file whose content changed (a
checkout, a revert, an edit) gets the clock again, never an older time. Losing
this file costs only rebuilds, never data.

### File modes across a restart

jj records only the executable bit, so jjfsd keeps the other permission bits
of tracked files itself, in `modes` in the state directory. After a restart a
clean tracked file shows the mode it showed before, if that mode was set by a
`chmod` while the file was clean, or was carried through the checkout that
made it clean (a new or edited file committed, a renamed file, a file a rule
stopped ignoring). A record names the path, content id and executable bit, so
a mode never shows on other content; without one the file shows 644 or 755.
A restart with `--read-only` shows every tracked file at 644 or 755: it does
not read `modes`.

* `modes` is a log: a header, then one line per change, the last line for a
  path wins. A `chmod` of a clean tracked file appends one line and syncs the
  file's data (`fdatasync`) before it answers. Appends go into zeros written
  ahead at the end of the file (64 KiB at a time), so that sync writes no file
  system metadata. If the append or its sync fails, the `chmod` is refused
  (`ENOSPC`, `EDQUOT`, `EROFS`, else `EIO`), the line is cut off again and the
  mode stays as it was. A `chmod` to the mode on record writes nothing, unless
  an earlier write failed: then the next `chmod` rewrites the file. Whole
  rewrites (a temporary file, `fsync`, rename, a sync of the directory) hold
  the records alone: a checkout does one before it changes any file, a
  `chmod` does one once the log holds more than twice as many lines as
  records plus 1,024, and a start does one after it found damage. A snapshot
  never writes the file.
* Cost: each write runs under the inode lock, so every other request of the
  mount waits for it. A `chmod` costs one `fdatasync` of the state disk,
  whatever the number of records. Measured on the shared Linux build VM (ext4
  on a network disk, release builds, 3 interleaved runs, median):
  `chmod -R go-r` then `go+r` over 10,000 clean tracked files takes 3.0 s +
  3.0 s (0.16 s + 0.13 s without the store).
* Limitations: a renamed file whose rename was snapshotted, but which jjfsd
  lost to a stop before the checkout that follows that snapshot, comes back
  644/755, or at the mode of a record on file for the same path and content
  (a new or edited file comes back as a change, with its mode; in
  `jjfsd-legacy` it comes back 644/755 too); a path remembers the mode of
  one version, so `jj undo`, `jj restore` or a checkout of an older commit
  shows an older version of a file at 644/755 if a newer version of that path
  took a mode (as on `main` and in stock jj, which gives every file a checkout
  writes 644/755); a checkout whose write fails (a full disk) keeps its modes
  in memory until the next write that succeeds; a checkout retried after its
  apply pass failed repeats the move of unread directories, so after an
  exchange a file with the same content at the same place in both can show
  the other one's mode; in `jjfsd-legacy`, a `chmod` through a handle of a
  file the user has since unlinked or replaced is recorded for the path the
  file had, replacing the record of the file now there (which then comes back
  644/755; `jjfsd` changes only the old file); records
  of paths that no longer exist are never pruned. A `chmod` repairs each case. Only regular files are covered:
  directories show the mode they show on `main`. Set-id and sticky bits are
  kept like the others, as for ignored files in the overlay index.
* Format: a `jjfsd-modes 3` line, then one line per change: a path with its
  record, `<path>\t<content id in hex>\t<f|x>\t<octal mode>`, or the path
  alone, which removes its record. The path is escaped as in `clean-times`
  (`\\`, `\t`, `\n`, `\r`); the mode has an execute bit exactly when the
  flag is `x`. Zeros after the last line are room for appends. A
  `jjfsd-modes 2` file (an earlier build of this store, one
  line per path) is read and rewritten.
* A damaged `modes` does not stop a start. jjfsd skips each line that does
  not parse (each line stands alone, so the records after it still count; a
  skipped removal leaves the older record of its path), stops at a last line
  without a newline (an append cut off by a crash, which was never
  acknowledged), and starts with no record if the first line is wrong. Then it
  logs a warning that says what it skipped and dropped, keeps the file under a
  second name, `lost-modes-<seconds>` in the state directory (a hard link,
  which needs no space on a full disk), and rewrites `modes`. Files whose
  records were dropped show 644 or 755. An empty file is an empty store. Only
  a `modes` that jjfsd cannot read (no permission, a directory) fails the
  start; the error names the file and says to move it aside.

## Registration With jj-daemon

jj-daemon today has `serve [--socket] [--registry]` and
`workspace add DEST --backing DIR ...`. The VFS needs one new command:

```text
jj-daemon workspace add-vfs --repository-id <id> --workspace-name <name> \
    --mount <dir> [--backing <dir>]
```

* It writes a registry entry whose `client_root` is the mount path, and writes
  nothing into the mount.
* `--backing` names a local backing repository. It is used until jj-daemon can
  load workspaces from jj-server; after that, the workspace lives in
  jj-server.

Then `jjfsd --mount <dir> ...` serves that workspace, and jj commands run
inside the mount reach jj-daemon through the `.jj` marker.

## The `.jj` Marker

jjfsd serves a `.jj` directory at the mount root whose contents cannot be
changed:

| Path | Content |
|---|---|
| `.jj/working_copy/type` | `jj_daemon` |
| `.jj/working_copy/workspace` | TOML with `repository_id` and `workspace_name` |
| `.jj/daemon.sock` | a symlink to jj-daemon's absolute socket path |
| `.jj/repo/store/type` | `jj_daemon` |

Every write under `.jj` fails with `EACCES` or `EPERM`: the files are mode 0444
and the directories 0555, so the kernel (`default_permissions`) usually answers
`EACCES` before jjfsd is asked, and jjfsd answers `EPERM` for whatever reaches
it. `.jj` is never part of a snapshot,
and the name `.jj` at the root is reserved in every protocol message.

## Permissions

* The mount uses `default_permissions`, so the kernel checks modes, and does
  not use `allow_other`: only the user who mounts it can enter it.
* The mount is owned by the user who runs jjfsd.
* jj-daemon's socket directory has mode 0700, and jj-daemon checks the
  caller's uid.

## Writes and Snapshots

Writes go to local files in the state directory. jj-daemon asks
for a snapshot over the `Control` stream, writes the commit, and then sends a
checkout that retires what the snapshot saw (see "Snapshot semantics" in the
proto). After a crash before a snapshot, the next start shows new and edited
files again (see above). Renames and deletions of files that jj has are only in
memory until a snapshot.

`fsync` and `fdatasync` on a changed file sync its bytes, their directory and
the index of the state directory. That holds until a checkout retires the file
and deletes its bytes there: from then on its content is only jj-daemon's, as
durable as jj-daemon's store makes it. On a file unchanged since the last
checkout they do nothing. `fsync` on a directory syncs the index.

* A snapshot leaves out untracked paths that a `.gitignore` or jj-daemon's
  excludes files ignore, such as build output. They stay in the state
  directory, and a checkout keeps them unless the new tree has something else
  there. A change of a tracked file is reported whatever the rules say.
* jj trees hold no empty directories. An empty directory is not in a
  snapshot, and a checkout keeps every directory that held no file or symlink
  at any depth before the checkout (created locally, or emptied locally) as a
  local directory until it is removed. Such a directory is not a dirty entry,
  so it never makes a checkout from a jj command fail with "files changed".
* Reads name the origin path of an object (where it is in the committed
  tree), even after a local rename.
* Hard links work between ignored files only (build outputs: cargo links
  each build script and binary): both names are one inode with one bytes
  file, kept across restarts. Linking a tracked or changed file, or to a name
  that would not be ignored, fails with `EPERM`, since jj trees have no hard
  links. A rename (or exchange) moves a linked name, or a directory holding
  one, only where each linked name stays ignored (judged by the rules above
  the destination and the rule files inside the moved directory, which move
  with it; a file whose other name waits to be linked again after a restart
  counts as linked); elsewhere it fails with `EXDEV` before anything changes,
  and `mv` copies instead. A `.gitignore` is never linked from or to. A name
  that a rule change makes visible becomes a file of its own, with a copy of
  the bytes, at the next snapshot (a handle open on the file before that
  keeps writing to the other names); one whose path a checkout tracks gives
  way to the tree, and the other names keep the bytes.

## Tracing

With `OTEL_EXPORTER_OTLP_ENDPOINT` set to an OTLP/HTTP collector, such as
`http://localhost:4318`, jjfsd exports an OpenTelemetry span for each snapshot
and checkout that jj-daemon asks for, in the trace of the jj command behind
it. Only `http://` is supported.

Set `OTEL_TRACES_SAMPLER=parentbased_always_off` too. jjfsd then only continues
the trace of a jj command, and starts none for background snapshots.

`src/telemetry.rs` says what a span carries. Paths are never in it.

## Test Data

Until jj-daemon loads workspaces from jj-server, tests use a local backing
repository registered with `workspace add-vfs --backing`.

## Random Tests

The model tests ([write_model.rs](tests/write_model.rs)) and the excludes
parity tests ([excludes_parity_with_jj_lib.rs](tests/excludes_parity_with_jj_lib.rs)),
on their own and under `on_core`, run a few seeds by default: the first ten and
those that, with them, reached every line that the first 300 reached when they
were picked ([seeds.rs](tests/write_support/seeds.rs)). The scheduled workflow
[random-full](../../.github/workflows/random-full.yml) runs 300 of each every
night, from another first seed each day.

With `CARGO_OFFLOAD=1`, a variable of these tests that does not start with
`JJ_` (`MODEL_*`, `PARITY_*`, `JJFSD_DIFF_*`) reaches the build VM only when
named in `CARGO_OFFLOAD_FORWARD_ENV` (see `docs/build-vm.md` in gcs-jj-infra).

* **`JJ_VFS_FULL_RANDOM=1`:** 300 seeds, from `MODEL_SEED` and `PARITY_SEED`
  (1 and 0 unless set). Any other value is off.
* **`MODEL_SEED`, `MODEL_COUNT`, `PARITY_SEED`, `PARITY_CASES`:** other seeds.
  Every seed runs, on as many threads as the machine has; a failure lists each
  failing seed with the command that runs it alone, which adds its
  variables to `CARGO_OFFLOAD_FORWARD_ENV` so that it runs that seed with
  cargo-offload too. A differential replay line does the same.
* **New default seeds:** the extras hold only for the code and the random draws
  they were picked with. After a change to a generator of these tests (a new
  step, another order of draws) or to the code they reach, run
  [ci/pick-seeds.sh](../../ci/pick-seeds.sh) on Linux (it needs `cargo-llvm-cov`)
  and paste the extras it prints into each test's plan. Until then the nightly
  run is what catches what they miss.
* **The differential profiles** below are not in the nightly run: every run
  takes all their seeds. Their seeds stay fixed: about a third of other seeds
  find differences between the two jjfsd that
  [jjfsd-differences.md](../../docs/jjfsd-differences.md) does not name yet, so
  new seeds there would fail for that and not for a fault.

## Testing Against jj-daemon

The conformance test, `crates/jjfsd/tests/conformance.rs`, runs the real
jj-daemon from the jj fork (`cargo build -p jj-cli -p jj-daemon` there) on a
local backing repository whose fixture has a 10 MiB file and a directory of
1,500 entries. It covers every `VfsObjects` RPC, the `Control` stream with a
scripted handler, and FUSE mounts through the `jjfsd` binary: edits and their
snapshots, an editor's save, chmod, a directory rename, nested `mkdir`,
`rmdir`, a new symlink, a file rename, running a script, throttled saves, `jj
status`, `jj describe`, `jj new`, `jj edit` and `jj log` in the mount, and
jj-daemon restarting or going away for good.

Build the fork at the commit in [ci/jj-fork-rev](../../ci/jj-fork-rev), as CI
does: the tests use commands, such as `jj-daemon debug stats`, that the fork's
main may not have yet.

```sh
JJ_DAEMON_BIN=<fork>/target/debug/jj-daemon JJ_VFS_REQUIRE_DAEMON=1 \
    JJ_VFS_REQUIRE_E2E=1 cargo test -p jjfsd --test conformance
```

`JJ_BIN` names the fork's `jj`; by default, the `jj` next to `JJ_DAEMON_BIN`.
Without `JJ_DAEMON_BIN`, the test passes without checking anything.

## The jjfsd of Before

`jjfsd` runs on `core_vfs`. Until `core_vfs_reimpl` is deleted, the package
[jjfsd-legacy](../jjfsd-legacy/Cargo.toml) builds the jjfsd that ran on it. Only
tests use it, to compare the two. Nothing installs it, and `jjfsd` never falls
back to it. [The differences](../../docs/jjfsd-differences.md) are listed.

* **The mount tests** need it: `cargo build -p jjfsd-legacy`, then `cargo test -p
  jjfsd --test mount`. `JJFSD_LEGACY_BIN` can name another build of it.
* **The acceptance tests** were recorded with it: `cargo test -p jjfsd-legacy
  --test acceptance_as_jjfsd` runs them with it.
* **Tests that `jjfsd` passes, too:** `cargo test -p jjfsd-legacy`.

## Acceptance Scenarios

The scenarios in `crates/jjfsd/tests/acceptance` drive the jjfsd binary through
a FUSE mount and, over the control protocol, a fake jj-daemon. They use no
implementation types.

```sh
JJ_VFS_REQUIRE_E2E=1 cargo test -p jjfsd --test acceptance
```

* **`JJ_VFS_REQUIRE_E2E=1`:** a missing FUSE prerequisite fails the scenario.
  Without it, the scenario prints SKIPPED on stderr. The prerequisite is a real
  mount, tried once per test process.
* **`JJFSD_ACCEPTANCE_IMPL`:** `core_vfs` (the default), `core_vfs_read_only` or
  `legacy`, the implementation the run is about. Any other value
  fails the run. See below for the one that only reads.
* **`JJFSD_ACCEPTANCE_BIN`:** the jjfsd binary to run, by default the one cargo
  built with the tests. `jjfsd --version` names the crate of the dispatcher the
  binary serves with, and the jj-lib it links. A binary that is missing, names
  no dispatcher or names another one than the implementation's fails every
  scenario, with or without `JJ_VFS_REQUIRE_E2E`. The fake jj-daemon takes the
  jj-lib version from the binary.
* **`JJFSD_ACCEPTANCE_PASSTHROUGH`:** `on` (the default) or `off`, what every
  jjfsd is told about FUSE passthrough. `JJFSD_PASSTHROUGH` in the environment
  of the tests changes nothing. Every jjfsd gets `--fuse-threads 8` too, unless
  a scenario needs another number.
* **[as_root.sh](tests/acceptance/as_root.sh)** runs the tests as root, once
  with passthrough and once without. The kernel grants passthrough only to real
  root, so an ordinary run never tests it. The script fails if the manifest does
  not say that passthrough was active.
* **`JJFSD_ACCEPTANCE_MANIFEST`:** a file that gets one JSON line per scenario:
  its name, its outcome (`green`, `known red`, `skipped`, `left out`,
  `failed`), the FUSE
  threads and the binary's path, SHA-256 and dispatcher. `passthrough` says
  whether the kernel really served a file without jjfsd (`active` or
  `inactive`), measured once per binary; `inactive` is usual without
  `CAP_SYS_ADMIN`. It is `not measured` for a run that was skipped or left
  out, and for a jjfsd that only reads. Lines are appended, so name a new file
  for each run.

Each scenario prints one outcome:

* **GREEN:** every check held.
* **KNOWN RED:** a recorded defect failed as expected.
* **FIXED:** a known red passed, so its `expect_red_for` wrapper has to go.
* **SKIPPED:** a prerequisite is missing.
* **LEFT OUT:** the scenario, or the part of it that is named, changes
  something, and the run is about a jjfsd that only reads.
* **FAILED:** a message that starts with `RED:` is about jjfsd, any other about
  the harness. A scenario that takes longer than 10 minutes fails: a watchdog
  kills the jjfsd it started, so that calls blocked on the mount return.

A scenario ends with a stop, and jjfsd has to exit with status 0 then, or with 3
if the scenario says that it leaves changes that no checkout has retired.
Status 3 with only the message that ignored files could not be checked is
neither: a scenario that expects it also checks, after the next start, that
nothing is missing and that a snapshot finds no change.

### A jjfsd That Only Reads

`jjfsd --read-only` serves the committed tree. It refuses every change
and every checkout to another tree, and a snapshot finds no changes. The tests
pass the option by themselves. To run what only reads:

```sh
JJ_VFS_REQUIRE_E2E=1 \
    JJFSD_ACCEPTANCE_IMPL=core_vfs_read_only \
    JJFSD_ACCEPTANCE_BIN=<jjfsd> \
    JJFSD_ACCEPTANCE_MANIFEST=<new file> \
    cargo test -p jjfsd --test acceptance
```

A scenario runs up to its first change, or only the
parts without one, and says what it left out; one that is about changes is left
out whole, and so are the differential runs. Only this value of
`JJFSD_ACCEPTANCE_IMPL` does that, and every start then checks that the mount
refuses a new file, so a jjfsd that takes changes fails. The run is complete
when this holds, and the second command lists what was left out:

```sh
jq -s -e 'map(select(.name | startswith("differential/") | not)) | (map(.name) | unique | length == 47) and all(.outcome == "green" or .outcome == "known red" or .outcome == "left out")' <file>
jq -r 'select(.left_out) | "\(.name): \(.left_out)"' <file>
```

### Differential Runs

The tests under `differential::` carry out the same operations on two jjfsd
binaries, one step at a time, and compare the two mounts. Without variables both
sides are the built `jjfsd`, which checks that it agrees with itself. A run with
`JJFSD_ACCEPTANCE_BIN` compares that binary with the built one. A run that names
a binary fails if both sides are the same one. To compare two binaries:

```sh
JJ_VFS_REQUIRE_E2E=1 \
    JJFSD_DIFF_BASELINE_BIN=<jjfsd-legacy> JJFSD_DIFF_BASELINE_IMPL=legacy \
    JJFSD_DIFF_CANDIDATE_BIN=<jjfsd> JJFSD_DIFF_CANDIDATE_IMPL=core_vfs \
    JJFSD_ACCEPTANCE_MANIFEST=<new file> \
    cargo test -p jjfsd --test acceptance -- differential::
```

`JJFSD_DIFF_BASELINE_IMPL` and `JJFSD_DIFF_CANDIDATE_IMPL` default to `core_vfs`
(without `JJFSD_DIFF_CANDIDATE_BIN`, the candidate's to
`JJFSD_ACCEPTANCE_IMPL`), and each binary has to prove its implementation as
above.

| Test | What it runs |
| --- | --- |
| `full_profile` | Generated sequences of every operation, on tracked and ignored paths, with commits, checkouts and restarts |
| `generated_restarts` | The same with seeds that agree with a jjfsd on core_vfs. `full_profile` does not yet: some seeds find differences that [jjfsd-differences.md](../../docs/jjfsd-differences.md) does not name |
| `read_only_profile` | Generated sequences that change nothing through the mount, for a candidate that refuses changes there but takes snapshots and checkouts |
| `workflows` | The sequences in `tests/acceptance/differential/traces`: an editor's saves, a cargo build, restarts |
| `stress_profile` | Threads that race on each mount while snapshots run, with checks that hold in every order |
| `self_test::*` | The harness itself: a fault put into what it sees is found, shrunk, saved and replayed |
| `replay_a_trace` | The trace file `JJFSD_DIFF_REPLAY` names; without it, a workflow written to a file |

Such a candidate runs
`cargo test -p jjfsd --test acceptance -- differential::read_only_profile`.

* **What is compared:** after each step its result or errno, a snapshot with its
  tree, the dirty notice, and for every path its kind, mode, owner, size, bytes,
  link count, times and inode identity, `.` and `..` included. Every sequence
  then runs again on new mounts and compares only the results until the last
  step, because looking at everything warms every cache.
* **What is normalised:** inode numbers, times from the clock, generation
  numbers and listing order. The header of
  [side.rs](tests/acceptance/differential/side.rs) lists each rule and what is
  not looked at.
* **`JJFSD_DIFF_SEEDS=5,6,7`, `JJFSD_DIFF_STEPS=500`, `JJFSD_DIFF_ROUNDS=20`:**
  other seeds, longer sequences, more stress rounds.
* **Side by side:** the generated profiles run their seeds at once (half as
  many as the machine has threads, over all of them in one process: `cargo
  test`, as CI runs them; under nextest each profile has its own; `stress` runs
  outside this), each with mounts of its own. On a short step both jjfsd act
  before both are looked at, so the wait for the coarse clock before a look
  comes once per step instead of once per side; a checkout or a
  restart is acted on and looked at one side after the other.
* **`JJFSD_DIFF_FUSE_THREADS`:** the `--fuse-threads` of both sides, 8 by
  default.
* **A mismatch** fails the test with the step and the differences. The sequence
  and a shrunk one go to `JJFSD_DIFF_OUT`, by default `tmp/jjfsd-differential`
  in the target directory, with the command that replays them. A mismatch that
  does not come back on the same steps still fails, and says so.
* **Nothing passes by not running:** an empty sequence, a step on a file slot
  that nothing was opened in, a workflow with a step that returns an error, and
  an operation that never succeeded over a profile's default seeds all fail.
  After an `open` that failed, a step on its slot counts as `without_a_file` in
  the manifest.

The manifest gets a line for each sequence, with both binaries and the outcome
`agree`, `failed` or `skipped`. With the default seeds, a whole run of the
acceptance tests is complete when these hold:

```sh
jq -s -e 'all(.outcome == "green" or .outcome == "known red" or .outcome == "agree")' <file>
jq -s -e 'map(.name | select(startswith("differential/") | not)) | unique | length == 47' <file>
jq -s -e 'map(.name | select(startswith("differential/"))) | unique | length == 31' <file>
```

A run about two binaries has compared them only if this holds too. It is false
when jjfsd agreed with itself:

```sh
jq -s -e 'map(select(.baseline)) | length > 0 and all(.baseline.sha256 != .candidate.sha256)' <file>
```
