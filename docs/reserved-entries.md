# Reserved Entries

## Summary

jjfsd builds the mount's `.jj` marker itself today, so it knows about jj.
Reserved entries move that knowledge to jj-daemon:

* **Option A, the target:** When jjfsd attaches to a workspace, jj-daemon sends
  a list of opaque reserved entries: paths, contents and modes. jjfsd serves
  them read-only, keeps them out of snapshots, and does not interpret them. The
  first version sends the list only on attach and reconnect, and adds nothing
  else.
* **Option D, the interim step:** Before the protocol changes, the marker code
  moves behind a `MarkerProvider` interface inside jjfsd, with jj's marker as
  its only implementation. It produces the same reserved-entry list that option
  A later receives over the wire, so the switch replaces one provider with
  another.
* **`WorkspaceRef` stays:** Every RPC must name its workspace, and the #83
  review called `WorkspaceRef { repository_id, workspace_name }` reasonable and
  required. This doc agrees that a workspace reference is required and keeps it.
  Making its contents an opaque handle is a separate, optional step, described
  below with the reason for it.
* **User-created `.git` and `.jj`:** A `.git` or `.jj` directory that a user
  creates at any depth below the root is refused by jj-daemon at snapshot time
  today. A later, separate step lets jj-daemon name such directories as
  local-only, which jjfsd keeps on local storage and out of snapshots, still
  without knowing what they are.
* **Safety:** Reserved paths are validated like `repo_path` and cannot escape
  the mount; entry count, file size, total size and depth are capped.

The review of [PR #83](https://github.com/jj-vcs/jj-vfs/pull/83) agreed to keep
the marker files and `WorkspaceRef` as they are for now, and to discuss reserved
entries here, adopting them only if they do not overcomplicate the logic. That
condition shapes the proposal: option A is kept to one message and one list, and
the extensions that add scope (dynamic updates, local-only directories, an
opaque handle) are listed separately so they can be judged on their own.
Decision requested: adopt D now and A when the protocol next changes, or stay on
the current marker.

## Problem

The [design
doc](https://github.com/jj-vcs/jj-vfs/blob/main/docs/design.md#key-design-decisions)
on `main` states that jj-vfs is unaware of VCS concepts and exchanges only
`TreeId`, `FileId` and `SymlinkId` with the VCS. jjfsd breaks that rule in two
places:

* **The marker:** jjfsd serves a read-only `.jj` directory at the mount root
  ([crates/jjfsd/src/marker.rs](../crates/jjfsd/src/marker.rs),
  [crates/jjfsd/README.md](../crates/jjfsd/README.md)), so that jj run inside
  the mount finds jj-daemon:

| Path | Content |
|---|---|
| `.jj/working_copy/type` | `jj_daemon` |
| `.jj/working_copy/workspace` | TOML with `repository_id` and `workspace_name` |
| `.jj/daemon.sock` | Symlink to jj-daemon's socket |
| `.jj/repo/store/type` | `jj_daemon` |

* **The reserved name:** jjfsd rejects writes under `.jj` with `EPERM`, leaves
  `.jj` out of every snapshot, and the protocol reserves the root name `.jj` in
  every message
  ([jjfsd.proto](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto)).

A second VCS, or a change in jj's marker layout, would need jjfsd code changes.
The file names, the TOML format and the socket convention are jj's business.

A smaller point is workspace identity. Every RPC carries `WorkspaceRef {
repository_id, workspace_name }`, and `ListWorkspaces` returns an
`operation_id`. jjfsd passes both along without interpreting them, so they break
no behaviour rule; only their field names and the `--workspace
<repository_id>/<workspace_name>` syntax are jj's.

## Constraints

* **jj's workspace discovery:** jj finds a workspace by walking up from the
  current directory to a `.jj` directory and reading `working_copy/type`. The
  marker must exist as real directory entries in the mount, before any jj
  command runs.
* **No change in behaviour:** Users see the same `.jj` contents under every
  option, and writes under it still fail.
* **Trust:** jj-daemon's socket sits in a directory with mode 0700, and
  jj-daemon checks the caller's uid. jjfsd checks no peer credentials: it trusts
  the socket path given on its command line. jjfsd still validates what it
  receives, because a bug in jj-daemon, or a wrong socket path, must not let it
  serve entries outside the mount or exhaust jjfsd's memory.
* **Protocol evolution:** `jjfsd.v1alpha` adds features through minor versions
  and `Hello` feature names; a major version change refuses old peers.
* **Simplicity:** The #83 review accepts reserved entries only if they do not
  overcomplicate the logic.

## Design

### Reserved entries (option A)

A reserved entry describes one node:

```proto
message ReservedEntry {
  // Relative to the mount root, validated like repo_path.
  string path = 1;
  oneof kind {
    bytes file_contents = 2;
    string symlink_target = 3;
    ReservedDirectory directory = 4;
  }
  // Only the executable bit is honoured; everything is read-only.
  bool executable = 5;
}

message ReservedDirectory {}
```

jj-daemon sends the full list in a new `AttachAccepted` message, the first
message it sends on the `Control` stream after `ControlAttach`. jjfsd mounts
only after it has the list. On reconnect, jj-daemon sends the list again and
jjfsd replaces the old one and invalidates the kernel's cached entries for the
paths that changed. There is no other way to change the list.

jjfsd's rules, none of which depend on what the entries mean:

* **Reserved roots:** The first path component of each entry is a reserved root.
  Every path at or below a reserved root is reserved, whether or not an entry
  names it.
* **Read-only:** `create`, `mkdir`, `write`, `setattr`, `unlink`, `rename` and
  `link` at or below a reserved path fail with `EPERM`, including a rename of
  another file onto a reserved name.
* **Serving:** Files have mode 0444, or 0555 when `executable` is set;
  directories 0555; symlinks return their target. Missing parent directories are
  created implicitly.
* **Snapshots and checkouts:** Reserved paths never appear in a
  `SnapshotResult`. A `ReadTree` result that contains a reserved root name is an
  error from jj-daemon, and jjfsd hides that entry and logs it.
* **Precedence:** A reserved root shadows a tree entry or a local entry of the
  same name. jj-daemon chooses names that do not collide with tracked files.

jj's marker becomes four entries built by jj-daemon, which already knows the
repository id, the workspace name and its own socket path. jjfsd then contains
no `.jj`, no `jj_daemon` and no TOML. Compared with today, jjfsd gains one
message, one validation function and a list it serves; the read-only and
snapshot rules already exist for `.jj` and become rules over the list.

### Marker provider (option D)

Option D changes no protocol message. Inside jjfsd:

```rust
/// Supplies the read-only entries at the mount root.
pub trait MarkerProvider: Send + Sync {
    fn reserved_entries(&self, workspace: &WorkspaceInfo) -> Vec<ReservedEntry>;
}
```

* `JjMarker` implements it with today's four files; it is the only module that
  names `.jj`.
* The serving, `EPERM`, snapshot exclusion and validation code works on
  `Vec<ReservedEntry>` and is the same code option A uses.
* Option A adds a `DaemonProvidedMarker` that returns the list from
  `AttachAccepted`. jjfsd picks it when jj-daemon advertises the
  `reserved_entries` feature in `Hello`, and falls back to `JjMarker` otherwise.

D is invisible to users and needs no change in jj-daemon. It contains the jj
knowledge in one place but does not remove it, so the design doc's rule holds
only once A ships.

### Optional: opaque workspace handle

This step is where this doc differs from the #83 review, which called
`WorkspaceRef` reasonable and required. Both agree a workspace reference is
required on every RPC. The difference is only its shape: two named string fields
whose meaning is jj's, or one `bytes workspace_handle` that jj-daemon mints and
jjfsd compares for equality. The reason to prefer the handle is the same as for
the marker: another VCS may not name workspaces by a repository id and a name.
The reason to wait is that jjfsd already treats the two fields as opaque, so
nothing breaks today.

The proposal is therefore to keep `WorkspaceRef` through option A, and to
replace it with a handle only when a second VCS, or a change in how jj names
workspaces, needs it. `WorkspaceInfo.operation_id` can be dropped at the same
time: jjfsd does not use it, and jj-daemon decides whether a checkout applied by
comparing root trees in `ControlAttach`.

### Optional: dynamic updates

A `ReservedEntries` message that jj-daemon could send at any time, for example
when its socket path changes, would need jjfsd to swap the set while the mount
is live. It is left out of option A until a case needs it; a reconnect already
refreshes the list.

### User-created `.git` and `.jj`

Users create `.git` and `.jj` directories below the root: a `git clone` inside
the workspace, a test fixture, or a nested jj repository. jjfsd stores them like
any other directory today, and jj-daemon refuses a snapshot that contains one,
so the jj command fails until the user removes it. The root `.jj` cannot be
created, because it is reserved; a root `.git` gets the same refusal as a nested
one.

That refusal is safe but blunt. A future step, separate from option A and adding
scope to it, is a local-only treatment that keeps jjfsd VCS-agnostic:

* **Local-only names:** `AttachAccepted` gains a list of directory names, for
  example `.git` and `.jj`, that jj-daemon wants kept out of commits at any
  depth below the root.
* **Local storage:** jjfsd serves a matching directory and everything under it
  from its local overlay, never includes it in a snapshot, and keeps it across
  checkouts, as it keeps empty local directories today. Changes inside it do not
  count as dirty.
* **Collisions:** A checkout that would place a tracked entry at a local-only
  path fails with a new error code, `CONTROL_ERROR_CODE_PATH_CONFLICT`, naming
  the path. `DIRTY` would be wrong here: it tells jj-daemon to report "files
  changed during the command; retry", and a retry fails the same way. jj-daemon
  reports the path and asks the user to move the local directory.
* **Persistence:** Local-only directories must survive a jjfsd restart, so they
  depend on the overlay's write-ahead log, which does not exist yet. Until then,
  jj-daemon keeps refusing.

### Validation and limits

jjfsd validates every reserved entry, and every local-only name once they exist,
before mounting, and refuses the whole list, with an error on the `Control`
stream, if any check fails:

* **Paths:** Non-empty UTF-8, `/`-separated, no leading or trailing `/`, no
  empty, `.` or `..` components, no NUL, and at most 4 components. Such a path
  cannot escape the mount, whatever symlinks exist, because jjfsd resolves it in
  its own inode tree and never on the host filesystem.
* **Consistency:** No two entries with the same path, and no entry below a file
  or symlink entry.
* **Sizes:** At most 64 entries, 64 KiB per file, 256 KiB in total, and 4 KiB
  per symlink target.
* **Symlink targets:** Served as given. A target can point outside the mount, as
  `daemon.sock` does, and the kernel resolves it with the caller's own
  permissions, so jjfsd grants no access the caller does not already have.
* **Local-only names:** Single path components with the same character rules; no
  wildcards.

## Migration

1. **Option D:** Refactor jjfsd behind `MarkerProvider`. No protocol or
   behaviour change.
2. **Protocol minor version:** Add `AttachAccepted`, `ReservedEntry` and the
   `reserved_entries` feature. `WorkspaceRef` is unchanged.
3. **jj-daemon:** Build the four marker entries and advertise the feature. jjfsd
   now uses `DaemonProvidedMarker` against new daemons and `JjMarker` against
   old ones.
4. **Next major version:** Remove `JjMarker` and the `.jj` comment in the proto.
5. **Later, each on its own merit:** the opaque handle, dynamic updates, and
   local-only directories after the write-ahead log lands.

## Alternatives Considered

| Option | jjfsd VCS-free | Protocol change | Scope | Notes |
|---|---|---|---|---|
| A: reserved entries from jj-daemon | Marker yes; `WorkspaceRef` kept | Additive | jjfsd and jj-daemon | Target |
| B: no marker; jj asks jj-daemon by path | Yes | None in jjfsd | jj's workspace discovery | Every jj command must find and query jj-daemon first |
| C: status quo, marker built in jjfsd | No | None | None | jj code spread through jjfsd |
| D: marker provider in jjfsd | No, but contained | None | jjfsd only | Interim step towards A |

**Option B** removes the marker entirely: jj looks up the current directory in
jj-daemon's registry, which already records each workspace's mount path. It
changes jj's workspace discovery for every user, contacts a daemon on every
command, and fails when jj-daemon is down, so it is a poor fit for upstream jj.

**Option C** is what runs today. It works, but each change to jj's marker needs
a jjfsd release, and a second VCS would add more special cases.

## Open Questions

* **Mount before attach:** Should jjfsd mount with an empty root and add
  reserved entries after attach, or block mounting until it has them, as
  proposed? Blocking is simpler; mounting early lets the user see an error
  inside the mount.
* **Opaque handle:** Is there a second VCS, or a planned change in jj's
  workspace naming, that would justify replacing `WorkspaceRef`?
* **Local-only scope:** Are names enough, or will jj-daemon need patterns such
  as `*.lock` or depth limits? Each addition weighs against the review's "do not
  overcomplicate" condition.

## Test and Validation Plan

* **Option D:** New tests pin today's four marker files before the refactor and
  pass unchanged after it, and a test provider with a different root name proves
  jjfsd has no hard-coded `.jj` left.
* **Validation:** Unit tests reject `..`, `.`, an absolute path, an empty
  component, NUL, too many components, a duplicate, an entry below a file, an
  oversized file, and an oversized list.
* **Read-only:** FUSE tests that every mutating operation at or below a reserved
  path fails with `EPERM`, including a rename onto a reserved name.
* **Snapshots:** A snapshot after touching every reserved path contains none of
  them.
* **Reconnect:** Breaking the `Control` stream and sending a different list
  replaces the served entries and invalidates kernel caches.
* **End to end:** `jj status` inside the mount works with marker entries
  supplied by jj-daemon, and against an old jj-daemon through the `JjMarker`
  fallback.
* **Nested repositories:** A `git init` below the root still makes the snapshot
  fail with a clear error until local-only directories ship. Afterwards the
  `.git` directory survives a snapshot, a checkout and a restart, and a checkout
  that adds a tracked `.git` at the same path fails with `PATH_CONFLICT`, not
  `DIRTY`.
