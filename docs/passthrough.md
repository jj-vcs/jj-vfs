# FUSE Passthrough Policy

## Summary

FUSE passthrough lets the kernel serve `read`, `write` and `mmap` on an open
file straight from a local backing file, with no round trip to jjfsd. jj-vfs
makes it opt-in and decides it per open file:

* **Whole files only:** An open gets passthrough only when the file is fully
  assembled in one local backing file. Linux maps one open file to one whole
  backing file, so a chunked file cannot pass through chunk by chunk.
* **Size threshold:** Files above `passthrough.max_size` stay on the daemon
  path, where reads fetch only the chunks they touch and writes record dirty
  ranges. The setting defaults to passthrough off. Alexander Mikhailov proposed
  this opt-in by file size in the review of [PR
  #83](https://github.com/jj-vcs/jj-vfs/pull/83), and the design doc's author
  agreed.
* **Assembly before passthrough:** The first open of a cold file is served by
  the daemon while jjfsd assembles the backing file in the background. Opens
  after the last handle closes get passthrough. Files up to one chunk are
  assembled during `open`.
* **Shared and private backing files:** Read-only opens may share one assembled
  file per content. A writable open always gets a private copy for its inode, so
  its writes can never reach another path with the same content.
* **Writes:** Passthrough writes never reach jjfsd. A writable passthrough open
  marks the whole file dirty, and the next snapshot re-reads and re-chunks it.
* **Scratch storage:** Assembled files live in a scratch directory under jjfsd's
  state directory, on the same filesystem as the chunk cache, with reflinks
  where the filesystem has them. Clean, closed files are evicted
  least-recently-used under a byte budget; private copies with unsnapshotted
  writes are never evicted.

Chunking stays inside jj-vfs, as the [design
doc](https://github.com/jj-vcs/jj-vfs/blob/main/docs/design.md#large-file-chunking)
on `main` requires, so the passthrough policy can change without touching
jj-daemon or jj-server. Chunk boundaries and manifests are in
[chunking.md](chunking.md).

## Problem

The design doc lists `FUSE_PASSTHROUGH` in the kernel API and claims `O(log N)`
partial reads and writes for chunked files. The two do not combine. Today
passthrough is off in jjfsd: `PassthroughData` in
[crates/core_vfs/src/inode.rs](../crates/core_vfs/src/inode.rs) is an empty enum
with no values, and `open` in
[crates/core_vfs/src/filesystem.rs](../crates/core_vfs/src/filesystem.rs) takes
no `ReplyOpen`. Every read and write is a FUSE request answered by jjfsd. That
costs a context switch and a copy per request, which build tools that read
thousands of headers feel.

Turning passthrough on requires answering three questions: which opens get it,
where the backing file comes from when the content is chunked and remote, and
how jjfsd learns what changed when the kernel bypasses it.

## Kernel Constraints

Claims marked "to verify" come from reading kernel sources and documentation
during the #83 review. They must be checked against the minimum kernel jj-vfs
supports before implementation.

* **One whole backing file per open:** jjfsd registers a file descriptor with
  `FUSE_DEV_IOC_BACKING_OPEN` and answers `OPEN` with `FOPEN_PASSTHROUGH`. The
  kernel forwards offsets unchanged, so a backing file cannot be "chunk X for
  this range, chunk Y for that one"
  (`Documentation/filesystems/fuse/fuse-passthrough.rst`,
  `fs/fuse/passthrough.c`).
* **All or nothing per inode:** While a file is open, every open of its inode
  uses the same mode, and an open handle cannot switch modes. A second open with
  a different backing file fails with `EBUSY`, and a passthrough open while
  daemon-served opens exist fails with `ETXTBSY` (`fs/fuse/iomode.c`; error
  codes to verify).
* **Ranged maps target DAX devices:** Protocol 7.47 adds
  `FUSE_NOTIFY_BACKING_MAP` for per-range extent maps, but onto DAX devices, not
  regular files (to verify). fuser supports the single-backing-file design of
  protocol 7.40 (to verify).
* **Writes bypass the daemon:** Passthrough writes, `mmap` writes included, go
  to the backing file. The kernel updates the size and invalidates cached
  attributes, so `getattr` must answer from the backing file.
* **Privilege:** `FUSE_DEV_IOC_BACKING_OPEN` needs `CAP_SYS_ADMIN` (to verify).
  If so, a jjfsd running as an unprivileged user cannot use passthrough at all.
* **Stacking:** The backing file must sit on a local filesystem, not on another
  FUSE mount, within the kernel's stacking depth limit.
* **Writeback cache:** Whether passthrough opens are refused when the mount uses
  `FUSE_WRITEBACK_CACHE` is not verified; see open questions.

CernVM-FS, the closest precedent, has both content-addressed chunked files and
passthrough. It passes through only whole-file cache objects and never chunked
files (`cvmfs/cvmfs.cc`, `cvmfs_open`).

## Design

### Settings

| Setting | Default | Meaning |
|---|---|---|
| `passthrough.enabled` | `false` | Master switch; ignored without the needed privilege |
| `passthrough.max_size` | 256 MiB | Larger files always use the daemon path |
| `passthrough.sync_assemble_max` | 1 MiB | Files up to this size are assembled during `open` |
| `scratch.dir` | `<state-dir>/scratch` | Where assembled files live; same filesystem as the chunk cache |
| `scratch.max_bytes` | 10 GiB | Eviction budget for clean assembled files |

The defaults for `max_size` and `scratch.max_bytes` are placeholders until the
measurements in the test plan exist. At startup jjfsd checks that the chunk
cache and scratch share one filesystem and whether it supports reflinks, and
logs whether passthrough is active and, if not, why: switched off, missing
privilege, or a scratch directory on an unsuitable filesystem.

### Scratch layout

* **`scratch/content/<file-id>`:** One assembled file per clean content, created
  read-only. Every path with that content may share it, so nothing ever writes
  to it after assembly.
* **`scratch/inode/<ino>`:** A private copy for one inode, made when the inode
  is opened for write. It is the inode's dirty staging file, like the overlay's
  staging files for locally written files today.

On a filesystem with reflinks, a private copy is a `FICLONE` of the content file
and costs metadata only. Without reflinks it is a full copy, so on such
filesystems writable opens do not pass through: they stay on the daemon path,
with exact dirty ranges.

### Decision per open

On `open`, jjfsd gives passthrough when every condition holds:

1. Passthrough is enabled and jjfsd holds the needed privilege.
2. The file's size is at most `passthrough.max_size`.
3. For a read-only open, an assembled content file exists, or the file is small
   enough to assemble during `open`. For a writable open, the scratch filesystem
   supports reflinks, so jjfsd can make the private copy during `open`.
4. No daemon-served handle is open on the inode, and no passthrough handle on it
   uses a different backing file, so the kernel will not refuse the open.

Otherwise jjfsd serves the open itself. If only the assembly part of condition 3
failed, it starts background assembly, so a later open, after every handle on
the inode has closed, can pass through. Locally written files that were never
snapshotted already have a staging file in the overlay, which serves as their
private copy.

A writable open on an inode whose read-only handles pass through to a shared
content file meets condition 4 only if it can use the same backing file, which
it must not write. See open questions for this case.

The [core_vfs README](../crates/core_vfs/README.md) describes sharing one
backing handle among concurrent opens of an inode (`PassthroughData` and
`LogicalFileHandles`), so many readers of one header would cost one backing
file. That sharing exists in the README only; jjfsd has to implement it along
with this policy.

### Scenario

A build reads `model.bin` (40 MiB, 40 chunks) twice, with passthrough enabled:

1. First `open`: no assembled copy. jjfsd serves the open and starts assembly.
2. The build's reads go to jjfsd, which fetches only the chunks they touch.
3. Assembly fetches the remaining chunks into the chunk cache and reflinks all
   40 into `scratch/content/<file-id>`.
4. The build closes the file. The inode has no open handles.
5. Second `open`, read-only: the assembled file exists and is under 256 MiB, so
   jjfsd registers it and replies `FOPEN_PASSTHROUGH`.
6. Every later read is served by the kernel from the backing file.

A 20 GiB dataset read at a few offsets never reaches step 5: it exceeds
`max_size`, so it stays on the daemon path and costs a handful of chunk fetches,
not 20 GiB of disk and download.

### Assembly

jjfsd reads the file's manifest with `ReadManifest`, fetches missing chunks into
its chunk cache, and builds the content file:

* **Reflink first:** Chunk cut points are 4 KiB-aligned (see
  [chunking.md](chunking.md)), so each chunk can be cloned into place with
  `FICLONERANGE`, from offset 0 of its cache file to a 4 KiB-aligned offset in
  the content file. This works only when the chunk cache and scratch are on the
  same filesystem, and then assembly costs metadata, not data copies.
* **Copy fallback:** On filesystems without reflinks, or with cache and scratch
  on different filesystems, assembly copies the bytes, and the file then uses
  disk twice: once in the chunk cache and once in scratch. jjfsd may drop cached
  chunks of a fully assembled file to save space.
* **Atomic publish:** Assembly writes to a temporary name and renames to
  `scratch/content/<file-id>` only when complete and its size equals the
  manifest's `total_size`. An interrupted assembly leaves nothing that passes
  for a complete file.

Unchunked files, at most one chunk, are fetched with `ReadFile` and written
straight to scratch.

### Where scratch bytes come from

The design doc's author proposed in the #83 review that jj-daemon write fetched
content into scratch storage that jjfsd can hand to the kernel, so passthrough
needs no extra copy whatever the chunking. The options:

| Option | Copies through IPC | Coupling | Notes |
|---|---|---|---|
| jjfsd assembles from `ReadFile` bytes | One per byte | None beyond today | First step; works with any jj-daemon |
| Shared scratch directory | None | Same user, same filesystem | jj-daemon writes chunks; jjfsd reflinks them into its own file |
| File descriptors over `SCM_RIGHTS` | None | Raw Unix socket beside gRPC | jj-daemon opens the assembled file and passes the fd |
| jjfsd and jj-daemon in one process | None | One binary | The design doc's topology fallback |

The first option ships first. The shared directory is the next step: a new RPC
`MaterializeFile(file_id)` asks jj-daemon to place the content under an agreed
scratch root and returns a path relative to it. jjfsd then reflinks that file
into its own content file, so nothing jjfsd serves can write into jj-daemon's
cache. jjfsd validates the returned path the same way it validates `repo_path`
and refuses anything outside the scratch root.

### Writes and snapshots

* **Marking dirty:** A writable passthrough open marks the inode dirty with no
  ranges, takes the next `gen` value, and sends `WorkspaceDirty`, because jjfsd
  will not see the writes.
* **Snapshot:** For such a file, the snapshot re-reads the private copy,
  re-chunks it, and compares each chunk's hash with the base manifest. Unchanged
  chunks keep their ids and are not uploaded, but the whole file is read.
  Daemon-served opens keep exact dirty ranges and read only those.
* **Consistency:** If a writable handle is still open, the snapshot first clones
  the private copy with `FICLONE` and reads the clone, so it sees one consistent
  state. Writable passthrough exists only on filesystems with reflinks, so the
  clone is always available. The inode stays dirty with a `gen` newer than the
  snapshot while the handle remains open, so the following checkout does not
  retire it.
* **Attributes:** While a passthrough handle exists, and after it closes until
  the next snapshot, `getattr` reports size and times from the backing file.
* **Checkout:** [crates/jjfsd/src/checkout.rs](../crates/jjfsd/src/checkout.rs)
  keeps a live inode and invalidates it when its content changes. For an inode
  with open passthrough handles, that is not enough: new opens would need a
  different backing file while the old one is still registered, and the kernel
  would refuse them. jjfsd therefore detaches such an inode from its path, keeps
  it alive for its open handles like an unlinked open file, gives the path a new
  inode, and invalidates the directory entry. New opens see the new content; old
  handles keep the old content, as after a rename over an open file on a local
  filesystem.

### Eviction

* **Evictable:** A content file is evictable when no handle uses it. A private
  copy becomes evictable after a snapshot and the checkout that retires it, and
  after its last handle closes; jjfsd then renames it to the content file of its
  new `FileId` if none exists, or deletes it.
* **Never evicted:** Files with open handles, because the kernel holds them as
  backing files, and private copies with unsnapshotted writes, because they are
  the only copy of that data.
* **Policy:** Least recently closed first, until scratch is under
  `scratch.max_bytes`. Reflinked files count at their full size, an overestimate
  that keeps the budget safe on copy-only filesystems.
* **Restart:** Content files are never written after assembly, so they survive a
  jjfsd restart and are reused when their `FileId` is still current. Private
  copies follow the overlay's rules for staging files and are never reused as
  clean content. Orphaned temporary files are deleted at startup.

## Alternatives Considered

| Option | Reads | Writes visible to jjfsd | Disk | Status |
|---|---|---|---|---|
| Opt-in, whole assembled files (chosen) | Kernel speed after assembly | No; full re-read at snapshot | Assembled copies | Kernel with passthrough (Linux 6.9 or later, to verify) |
| No passthrough | One FUSE request per read | Yes, with ranges | Chunk cache only | Today |
| Passthrough for every file | Kernel speed | No | Every opened file assembled | Huge sparse reads fill the disk |
| Per-chunk ranged passthrough | Kernel speed, no assembly | No | Chunk cache only | Needs file-backed extent maps the kernel lacks |
| FUSE over io_uring, no passthrough | Cheaper requests | Yes, with ranges | Chunk cache only | Complements passthrough; protocol 7.42 or later, to verify |

**Passthrough for every file** gives the fastest reads but forces full assembly
of every opened file, so a tool that reads one page of a 20 GiB file downloads
and stores 20 GiB.

**Per-chunk passthrough** is the clean solution and is out of reach: the
kernel's ranged maps point at DAX devices. If they gain file-backed extents,
jj-vfs could map each chunk-cache file into its range with no assembly, and this
policy would become a fallback.

## Open Questions

* **Thresholds:** What defaults for `max_size` and `scratch.max_bytes` come out
  of the measurements below?
* **Writable open over shared readers:** When read-only handles pass through to
  a shared content file and a writable open arrives, the kernel allows neither a
  daemon-served open nor a different backing file (to verify). Should jjfsd fail
  that open, or give every passthrough open a private copy on reflink
  filesystems so the case cannot arise?
* **Writeback cache:** Does the kernel refuse or ignore `FOPEN_PASSTHROUGH` on a
  mount with `FUSE_WRITEBACK_CACHE`? If so, jjfsd must choose one of the two per
  mount.
* **Read-heavy large files:** Should a file above `max_size` that is read in
  full several times be promoted to passthrough, using read counts per inode?
* **Privilege:** If `CAP_SYS_ADMIN` is needed, how is it granted in practice: a
  file capability on the jjfsd binary, or a small privileged helper that opens
  backing files and passes them back?
* **Shared scratch trust:** With a shared scratch directory, should jjfsd verify
  materialised content against chunk ids before serving it, or trust jj-daemon
  as a same-user peer?

## Test and Validation Plan

* **Kernel facts:** Before implementation, confirm every "to verify" claim on
  the minimum supported kernel with small test programs, and record the results
  here.
* **Decision table:** Unit tests for the open decision: disabled, missing
  privilege, oversized, unassembled, small enough to assemble, writable on a
  filesystem without reflinks, and a daemon-served handle already open.
* **Kernel modes:** Integration tests on a kernel with passthrough that a second
  read-only open of a passed-through inode shares the backing file, and that a
  daemon-served open followed by an eligible open does not fail.
* **Isolation:** Two paths with the same content; write through a passthrough
  handle on one and check that the other path's bytes, and the content file, are
  unchanged.
* **Write visibility:** Write through a passthrough handle, `mmap` writes
  included, then snapshot. The snapshot must contain the new bytes, and a write
  made after the snapshot started must survive the checkout.
* **Checkout with open handles:** Check out a tree that changes a file held open
  through passthrough; old handles read the old bytes, and a new open reads the
  new bytes without an error.
* **Assembly:** Interrupt assembly at random points and check that no partial
  file is ever registered as a backing file.
* **Eviction:** Fill scratch beyond its budget and check that open files and
  private copies with unsnapshotted writes survive, and that the least recently
  closed clean file goes first.
* **Measurement gate:** Before any default changes, compare cold and warm build
  times on a large C++ tree, and sparse and full reads of 1 GiB to 20 GiB files,
  with passthrough off and on, on btrfs and xfs, and on ext4, where only
  read-only opens pass through and assembly copies.
