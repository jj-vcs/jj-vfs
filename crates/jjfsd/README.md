# jjfsd

jjfsd serves one jj workspace as a Linux FUSE mount. It reads and writes
content through jj-daemon over the `jjfsd.v1alpha` protocol
([crates/jjfsd-proto](../jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto)) and
opens no repository: it links `jj_lib` only for the `.gitignore` matcher, and
reports its version in errors. jj-daemon owns the repository, the operation log
and the commits; jjfsd owns the mount, the inodes and the writes not yet
snapshotted.

Status: proposal for demo 3. Everything here may still change.

## Command Line

```text
jjfsd --daemon-socket <path> --workspace <repository_id>/<workspace_name> \
      --mount <dir> [--state-dir <dir>] [--shutdown-wait <seconds>] \
      [--no-passthrough]
```

* `--daemon-socket`: jj-daemon's Unix socket. jjfsd connects, calls `Hello`,
  and exits if the protocol's major version differs. It trusts only this
  user's jj-daemon: the socket's directory (symlinks resolved) must belong to
  this user with mode 0700, as jj-daemon creates it, and the process on the
  other end must run as this user. Otherwise it refuses the connection.
* `--workspace`: the workspace to serve, as jj-daemon registered it. Exactly
  one `/` separates the repository id from the workspace name.
* `--mount`: an existing, empty directory to mount on.
* `--state-dir`: where jjfsd keeps staging files for written content. The
  default is a directory under `$XDG_STATE_HOME`.
* `--shutdown-wait`: on a stop with writes no snapshot has seen, how long to
  wait for jj-daemon to snapshot them, in seconds (default 5). A snapshot or
  checkout still running, or a snapshot answered whose checkout has not come
  yet, extends it up to three times as long. jjfsd says on stderr that it is
  waiting; a second signal unmounts at once.
* `--no-passthrough`: do not ask the kernel for FUSE passthrough; jjfsd serves
  every read and write of a locally kept file itself, for example to compare or
  benchmark the two. The environment variable `JJFSD_PASSTHROUGH` does the same
  with `off`, `0`, `false` or `no` (any case); `on`, `1`, `true`, `yes`, empty
  or unset keep passthrough on, and any other value is an error at startup. The
  flag wins over the variable.

jjfsd runs in the foreground until SIGINT, SIGTERM, SIGHUP or SIGQUIT, an unmount
from outside, or jj-daemon refusing the workspace on the `Control` stream
(`FAILED_PRECONDITION`, exit status 1) or running another jj-lib (see below)
while no write is unsnapshotted, and unmounts when it exits. A stop that leaves
changes no snapshot has seen exits with status 3, after an error that says where
their bytes are. It refuses a `--mount` directory that is not empty, and creates
the state directory with mode 0700.

While jj-daemon is down or restarting, however long, the mount stays and jjfsd
keeps reconnecting, at least every 2 s. Writes, and reads of what jjfsd already
holds, keep working; anything that needs jj-daemon, such as a directory or file
not read yet, fails with EIO; and jj commands in the mount fail until jj-daemon
is back and jjfsd has attached again. If jj-daemon refuses the workspace while
writes are unsnapshotted (for example, a root it cannot reconcile), jjfsd logs
an error, keeps the mount so those files can be copied out, and asks again
every 30 s. Writes not yet snapshotted live only in jjfsd's memory and state
directory. On a signal or an unmount from outside, jjfsd asks jj-daemon to
snapshot them and waits for that (`--shutdown-wait`); what is still not
snapshotted when it exits, or after a crash, leaves the workspace: the next
start moves its bytes to `lost-<unix seconds>` in the state directory, from
where they can be copied back by hand. Staging files have numbers, not names:
next to them, `manifest` lists every change the last snapshot walk (or the
count at a stop) saw, with the staging file of each written file, and
`origins` names the path each staging file was made for, including those made
after that walk. Both are plain text, one tab-separated line per entry. Each
walk syncs both, and an `fsync` of a changed file syncs `origins`, so they
survive a crash of the machine as of then; lines added to `origins` since
survive only a crash of jjfsd.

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
together. Stopping jjfsd before that snapshot moves the writes to `lost-*`,
whichever jj-daemon is running. With no unsaved writes, just upgrade both and
restart them together.

The write gate covers the operations that reach jjfsd as filesystem calls.
Stores into a `mmap(MAP_SHARED)` mapping of a file do not: the kernel accepts
them into its page cache without asking jjfsd. Once the mount is read-only the
kernel's later writeback of those pages fails with `EROFS` and the bytes are
dropped; only a process that calls `msync` or `fsync` sees the error.

Passthrough works on a writable mount as usual. While the mount is read-only no
new file is handed to the kernel for passthrough: the open is served by jjfsd
and a write through it fails with `EROFS`. A file handed over before the switch
stays writable by the kernel, which bypasses jjfsd, until it is closed. A new
open of such a file joins the existing hand-over and can write too, for as long
as any handle of the file stays open. That is
deliberate: passthrough applies only to ignored (overlay) files, which are never
snapshotted, while the gate protects unsaved writes to tracked files. A hand-over
in flight when the switch comes either completes first and counts as handed over,
or is refused.

Limitation: one jj-daemon runs per OS user and serves all of that user's mounts,
so every mount gets the same global settings. A different `$HOME` or
`$XDG_CONFIG_HOME` under one uid (sudo with a preserved environment, environment
overrides, containers, a shell with a project-local config) is not supported yet.
A later version can carry the client's config location in the attach, so that
jj-daemon reads global settings per workspace.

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

* A `chmod` of a clean tracked file rewrites the whole file (a temporary file,
  `fsync`, rename, a sync of the directory) before it answers. If a step fails
  it is refused (`ENOSPC`, `EDQUOT`, `EROFS`, else `EIO`) and the mode stays as
  it was; only when the directory sync fails is the new file already in place,
  so a restart before the next write can show the refused mode. A `chmod` to
  the mode on record writes nothing, unless an earlier checkout's write
  failed: then every `chmod` writes. A checkout rewrites the file once, before
  it changes any file; a snapshot never writes it.
* Cost: the rewrite runs under the inode lock, so every other request of the
  mount waits for it. Measured on a Linux VM (btrfs, release build, median of
  3 runs): a single `chmod` takes about 1.3 ms with few records and 7 ms with
  10,000 (p99 12 ms); `chmod -R go-r` then `go+r` over 10,000 clean tracked
  files takes about 126 s for both passes together (64 s + 62 s in the
  median run; 0.8 s without the store), and other file access stalls up to
  about 0.25 s meanwhile.
* Limitations: a file committed and then lost to a jjfsd stop before the
  checkout that follows its snapshot comes back 644/755, or at the mode of a
  record on file for the same path and content; a path remembers the mode of
  one version, so `jj undo`, `jj restore` or a checkout of an older commit
  shows an older version of a file at 644/755 if a newer version of that path
  took a mode (as on `main` and in stock jj, which gives every file a checkout
  writes 644/755); a checkout whose write fails (a full disk) keeps its modes
  in memory until the next write that succeeds; a checkout retried after its
  apply pass failed repeats the move of unread directories, so after an
  exchange a file with the same content at the same place in both can show
  the other one's mode; a `chmod` through a handle of a file the user has
  since unlinked or replaced is recorded for the path the file had, replacing
  the record of the file now there (which then comes back 644/755); records
  of paths that no longer exist are never pruned. A `chmod` repairs each case. Only regular files are covered:
  directories show the mode they show on `main`. Set-id and sticky bits are
  kept like the others, as for ignored files in the overlay index.
* Format: a `jjfsd-modes 2` line, then one line per path, sorted:
  `<path>\t<content id in hex>\t<f|x>\t<octal mode>`, the path escaped as in
  `clean-times` (`\\`, `\t`, `\n`, `\r`); the mode has an execute bit
  exactly when the flag is `x`. jjfsd does not start with a `modes`
  file it cannot read in full; the error names the file. To start anyway, move
  it aside: every tracked file then shows 644 or 755. Files written by earlier
  test builds of this feature (`version 1`) fall under this rule.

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

Writes go to local staging files and an in-memory dirty set. jj-daemon asks
for a snapshot over the `Control` stream, writes the commit, and then sends a
checkout that retires what the snapshot saw (see "Snapshot semantics" in the
proto). There is no write-ahead log yet, so a jjfsd crash before a snapshot
loses unsnapshotted writes from the workspace: their bytes end up in `lost-*`
(see above), under the staging file's name, with the path it was made for in
`origins`.

`fsync` and `fdatasync` on a changed file sync its staging file, the staging
directory and `origins`, so that the bytes survive a crash of the machine too
(in `lost-*`). That holds until a checkout retires the file and deletes its
staging file: from then on its content is only jj-daemon's, as durable as
jj-daemon's store makes it. On a file unchanged since the last checkout they
do nothing. `fsync` on a directory does nothing yet: names,
renames and deletions are only in memory until a snapshot.

* A snapshot carries every changed path: v1alpha has no ignore filtering, so
  build outputs are committed too and never dropped by a checkout.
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
