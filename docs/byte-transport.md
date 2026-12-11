# Bulk Byte Transport

## Summary

File bytes move between jjfsd and jj-daemon as gRPC streams over a Unix socket.
The [design doc](https://github.com/jj-vcs/jj-vfs/blob/main/docs/design.md#bulk-byte-transport)
on `main` keeps that as the baseline, expects its costs to be serious, and
defers faster transports. This doc compares them and proposes when to adopt
each:

* **Keep gRPC as the baseline and the fallback.** It works everywhere, including
  macOS and tests with a fake jj-daemon, and the kernel page cache already
  hides it for warm reads.
* **Where this doc differs from the design doc:** we do not yet know that the
  baseline's costs are serious. The one number we have is dominated by
  whole-file fetching, not by the transport. So the first step is to fix that
  and measure, not to replace gRPC.
* **Then add file descriptor passing (`SCM_RIGHTS`)** on a side socket, one fd
  per chunk, batched, plus `memfd`s for generated content. jjfsd receives open
  files instead of byte streams and assembles them itself.
* **Prefer fd passing over a shared cache directory.** It gives the same copy
  savings without a shared path layout, path validation or pinning.
* **Leave shared memory rings out** unless measurements show the small-file
  path is bound by copies, which nothing suggests today.

Related drafts, not yet merged: chunking
([#106](https://github.com/jj-vcs/jj-vfs/pull/106)) sets 1 MiB chunks with
4 KiB alignment; passthrough
([#107](https://github.com/jj-vcs/jj-vfs/pull/107)) decides when an open gets
`FUSE_PASSTHROUGH` and where its backing file lives; reserved entries
([#108](https://github.com/jj-vcs/jj-vfs/pull/108)) covers small entries that
stay inline in gRPC whatever this doc decides.

## Problem

On `develop`, jjfsd's gRPC client (`crates/jjfsd/src/cas_grpc.rs`) is still a
`todo!()`. The byte path below is the one in the open stack of pull requests
that implements it (from #91 on), and in jj-daemon, which lives in a jj fork,
not in this repository:

* **Reads:** `ReadFile` streams a byte range in messages of at most 1 MiB
  (`MAX_CHUNK_BYTES` in `jjfsd-proto`). jj-daemon reads from its jj-lib `Store`
  into a 1 MiB buffer and sends each full buffer. jjfsd collects the stream
  into one `Vec<u8>`.
* **Offsets:** jj-daemon serves `offset` by reading the content from byte 0 and
  discarding bytes up to the offset. Ranged reads of an unchunked file are
  therefore quadratic in total, until chunks have ids of their own (#106).
* **Whole-file fetch:** On the first read of a clean file, jjfsd fetches the
  entire file with one `ReadFile` (offset 0, no length) and keeps it in memory
  for the life of the inode. A one-byte read of a 1 GiB file costs 1 GiB of
  transfer and 1 GiB of memory, and two paths with the same content fetch and
  hold it twice.
* **Writes:** `WriteFile` streams a header and then data messages of at most
  1 MiB, read from the overlay's staging file. jj-daemon answers once it has
  stored the whole content; jjfsd allows it 8 MiB/s for that.
* **Page cache:** Clean files open with `FOPEN_KEEP_CACHE`, so repeated reads
  are served by the kernel and never reach jjfsd. jjfsd invalidates the cache
  when a checkout changes a file.
* **No content cache in jj-daemon:** jj-daemon caches file sizes only. Every
  `ReadFile` reads its store again.

So the transport is paid once per inode per jjfsd process for reads, and once
per snapshot for writes. It matters for cold reads of large files, for memory,
and for snapshots of large dirty files. Small warm files do not care.

## Constraints

* **Same user, same host.** jjfsd and jj-daemon run as the same user on one
  machine. Neither trusts the other more than that: a bug in one should not let
  it make the other serve wrong bytes or write outside its own directories.
* **Content addressing.** A `FileId` names immutable content, so caches never
  need invalidation, only eviction. Ids are opaque and minted by the backend.
* **Chunk-agnostic jj-daemon.** Per #106, jjfsd chunks every file above 1 MiB
  and stores manifests; jj-daemon only sees leaves and manifest nodes. No leaf
  `FileId` it serves exceeds 1 MiB, so any transport works per chunk, and only
  jjfsd can assemble a whole file.
* **gRPC stays.** tonic cannot carry file descriptors. Any fd transport is a
  side channel next to gRPC, negotiated in `Hello`.
* **macOS matters.** FUSE-T (a user-space NFS server) and macFUSE both serve
  every read through the daemon: there is no passthrough. `memfd_create`,
  `FICLONERANGE`, `openat2` and `MSG_CMSG_CLOEXEC` are Linux-only. macOS has
  `SCM_RIGHTS`, `fclonefileat` (whole-file clones only) and `O_NOFOLLOW_ANY`
  (to verify).
* **Reflinks need one filesystem.** `FICLONE` and `FICLONERANGE` need source and
  destination on the same filesystem, and one that supports reflinks (btrfs,
  xfs; not ext4 or tmpfs).
* **Passthrough needs jjfsd-owned backing files.** Per #107, jjfsd registers
  only files in its own scratch directory, so nothing jj-daemon does later can
  change bytes the kernel serves.

## Alternatives

### Baseline: gRPC streams on a Unix socket

Per MiB of a cold read, approximately:

* **Copies:** five to seven. Store reader into jj-daemon's buffer; protobuf
  encode into HTTP/2 frames; kernel socket send and receive (two); hyper's
  buffer into the decoded message; `extend_from_slice` into the file's `Vec`;
  the FUSE reply into the kernel. A file the kernel caches costs one more copy
  into the page cache.
* **Syscalls:** tens of socket reads and writes (HTTP/2 data frames default to
  16 KiB), plus eight FUSE requests at 128 KiB each, two syscalls apiece.
  Raising the FUSE `max_pages` reduces the latter (to verify with fuser).
* **Security:** Only bytes cross; jjfsd cannot be pointed at a path.
* **Lifetime:** Bytes live in jjfsd's memory until the inode goes. That is the
  real cost today, not the copies.
* **Crash safety:** A broken stream is an error; `ReadFile` is retried, and a
  `WriteFile` whose answer is lost is repeated and returns the same id.
* **Portability:** Everywhere.
* **Complexity:** Written, in the open stack.

### Shared local cache directory

jj-daemon writes each leaf to a directory both processes know, and answers a
`MaterializeFile(file_id)` RPC with a path relative to that root. jjfsd opens
the file, or reflinks it into its own scratch file. #107 proposes this as its
second step.

* **Copies:** One write by jj-daemon into the new on-disk cache, then one
  `pread` into jjfsd and the FUSE reply: about three. With a reflink into
  scratch and passthrough, jjfsd copies nothing and the total is about one.
  One small RPC per chunk, or per batch of chunks, instead of a stream.
* **Security:** jjfsd must refuse absolute paths, `..`, and symlinks anywhere
  under the root: `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` on
  Linux, `O_NOFOLLOW_ANY` on macOS, a single flag that refuses a symlink in any
  component. It must also check `S_ISREG` and the size. Files are mode 0444,
  but a same-user peer can rewrite them, so jjfsd either reflinks before use or
  trusts jj-daemon.
* **Lifetime and eviction:** jj-daemon owns eviction. Unlinking is safe on
  POSIX: an open file stays readable. The race is between the RPC answer and
  jjfsd's `open`; jj-daemon must pin the entry until jjfsd confirms, or jjfsd
  retries on `ENOENT`. Rewriting a file in place is forbidden.
* **Crash safety:** Write to a temporary name, rename into place when complete.
  Leftovers are swept at startup. Content files survive restarts of either
  process, which is the one thing this option does better than fd passing.
* **Portability:** Works on macOS; reflink there means `clonefile` of whole
  files, which covers one chunk but not 4 KiB-aligned assembly of many.
* **Complexity:** A new content cache in jj-daemon, a directory layout both
  sides agree on, a configured root, path validation, and a pin protocol.
  Moderate, and it couples jjfsd to jj-daemon's cache layout.

### File descriptors over Unix sockets (`SCM_RIGHTS`)

A second Unix socket, opened by jjfsd after `Hello` advertises it, carries
`sendmsg` with `SCM_RIGHTS`. A gRPC `OpenFiles(file_ids)` returns a token; the
fds arrive on the side socket under that token. One message carries up to 253
fds on Linux, so a 100 MiB file costs one RPC and one `sendmsg`, not a hundred.
jj-daemon passes an `O_RDONLY` fd of its cached leaf, or of a `memfd` for
content it generates, such as rendered conflicts.

* **Granularity:** jj-daemon is chunk-agnostic, so it passes one fd per leaf
  and jjfsd assembles. #107's table has jj-daemon pass an assembled file; that
  would make jj-daemon read manifests. This doc proposes amending #107 to
  per-leaf fds, with assembly in jjfsd as #107 already describes for chunks it
  fetched itself.
* **Copies:** jj-daemon writes each leaf once into its new on-disk cache, then
  jjfsd does one `pread` and the FUSE reply: about three. With `FICLONERANGE`
  from the received fd into scratch and passthrough, about one. jjfsd may also
  `mmap` the fd and reply from the mapping.
* **`memfd`:** jj-daemon creates it with `MFD_ALLOW_SEALING`, writes the
  generated bytes once, then seals it (`F_SEAL_WRITE | F_SEAL_SHRINK |
  F_SEAL_GROW`). jjfsd checks the seals with `F_GET_SEALS` and then knows the
  bytes cannot change, a guarantee no shared directory gives. Nothing touches
  disk. A memfd lives on tmpfs and can never be reflinked: passthrough needs a
  real copy into scratch, or registering the memfd directly (to verify).
* **Security:** No paths, so no path escapes. jjfsd checks the peer with
  `SO_PEERCRED` (`getpeereid` on macOS), checks `S_ISREG` and the size, and
  treats `MSG_CTRUNC` as an error. On Linux it receives with
  `MSG_CMSG_CLOEXEC`; on macOS it sets `FD_CLOEXEC` right after `recvmsg`.
  Without seals, a same-user peer could still change a regular file after
  passing it, so jjfsd reflinks or copies it into scratch before passthrough,
  as #107 requires anyway.
* **Lifetime and eviction:** The fd keeps the content alive; jj-daemon can
  unlink cache entries at any time with no pinning. jjfsd closes the fd when it
  has copied, reflinked or evicted the content. A memfd is freed with its last
  fd and counts as shared memory of the creating process's cgroup.
* **Crash safety:** Fds die with their process; the kernel closes fds still in
  flight on a closed socket. No files are left behind. Content does not survive
  a jjfsd restart unless jjfsd copied it into scratch.
* **Portability:** `SCM_RIGHTS` works on macOS. `memfd` does not exist there;
  use an unlinked temporary file, without seals. An `shm_open` object would
  support only `mmap`, not `pread` (to verify). macOS has no `SOCK_SEQPACKET`
  for Unix sockets (to verify), so use `SOCK_STREAM` with explicit framing
  everywhere.
* **Complexity:** A content cache in jj-daemon, a side socket, token matching,
  and fd hygiene. tokio has no ancillary-data API, so this needs `nix` or a
  small crate around `AsyncFd`. Moderate, and contained in `cas_grpc.rs` on one
  side and the `VfsObjects` service on the other.

The write direction works the same way: for a snapshot, jjfsd reflinks or
copies each new chunk of the staging file to a stable file and passes its fd to
jj-daemon, which stores it without a byte stream.

### Shared memory rings

A ring buffer in shared memory, with an eventfd or futex for signalling, cuts a
transfer to one copy in and none out. It needs its own framing, backpressure,
and recovery from a peer that dies mid-write, and it cannot provide a backing
file for passthrough. Worth a look only if many small files turn out to be
bound by copies rather than by per-request latency.

### Comparison

| | Copies per MiB (cold read) | IPC per file | Paths cross | Survives restart | macOS |
|---|---|---|---|---|---|
| gRPC (today) | ~5 to 7 | Stream, 1 MiB messages | No | No (memory) | Yes |
| Shared directory | ~3, or ~1 with reflink | RPC per chunk or batch | Yes | Yes | Yes, whole-file clones |
| `SCM_RIGHTS` | ~3, or ~1 with reflink | RPC plus one `sendmsg` per 253 chunks | No | Only via scratch | Yes, no `memfd` |
| Shared memory ring | ~1 | Ring entries | No | No | Yes, custom |

Both file-based options count jj-daemon's write into a content cache it does
not have today. Reflink figures assume btrfs or xfs, never tmpfs or ext4.

## Recommendation

1. **Stage 0, now: fix and measure the baseline.** Once #106 lands, read whole
   chunks by their own ids, which removes the quadratic offsets, and keep them
   in a bounded chunk cache on disk keyed by content rather than in the inode.
   Raise FUSE `max_pages` if fuser allows. Add the measurements below. This
   alone removes the memory problem.
2. **Stage 1: fd passing for reads.** Add a content cache to jj-daemon, the side
   socket and `OpenFiles`, negotiated in `Hello`, with gRPC as the fallback.
   Pass leaves above a size threshold (a placeholder of 64 KiB, well below the
   1 MiB chunk size) and every memfd jj-daemon generates. Smaller leaves stay
   inline: one RPC beats an RPC plus `sendmsg`.
3. **Stage 2: passthrough sources.** jjfsd reflinks received leaves into
   `scratch/content/` per #107, replacing that doc's shared-directory step.
   Where reflinks are missing, and for memfds, assembly copies from the fd.
4. **Stage 3: fd passing for snapshots,** once large dirty files show up in
   measurements as slow to snapshot.

The shared directory stays a fallback to reconsider only if restarts that lose
jjfsd's fetched content turn out to matter. The design doc's single-process
topology removes the question entirely and remains the last resort.

## Measurements

What we have, approximate, from one dry run of the demo (release builds, Linux
7.3, ext4 on NVMe, so no reflinks; one machine):

* **Cold `cat` of a 10 MiB file:** about 50 ms, so about 200 MiB/s end to end,
  including jj-daemon's store read and the whole-file fetch. One run right
  after a fresh start took about 670 ms, unexplained.
* **Warm `cat` of the same file:** about 3 ms, served from the page cache.

We have no numbers for the gRPC hop alone, syscall counts, CPU per MiB, memory,
large files, many small files, reflink filesystems, or macOS.

What to measure, each with gRPC, fd passing and, on Linux, passthrough:

* **Cold large reads:** 10 MiB, 100 MiB and 1 GiB, sequential and at random
  offsets, with jj-daemon's cache warm and the kernel's cold (unmount, or
  invalidate). `hyperfine` over `cat` and `fio`.
* **Many small files:** 10,000 files of 4 KiB read once, as a build reads
  headers. This sets the threshold below which bytes stay inline.
* **Cost per MiB:** CPU time of both daemons from `/proc/<pid>/stat`, syscall
  counts from `strace -c` or `perf trace -s`, and peak RSS of jjfsd.
* **Snapshot:** a 1 GiB dirty file, time from edit to `FileId`.
* **Filesystems:** ext4 (copies only) against btrfs or xfs (reflinks).
* **macOS:** the cold-read and small-file runs on FUSE-T and macFUSE, gRPC
  against fd passing.

A transport is worth its complexity if it at least halves cold-read time or CPU
per MiB for files of 10 MiB and above, without slowing the small-file case.

## Open Questions

* **Threshold:** Where is the crossover between inline bytes and fd passing?
* **#107 amendment:** Should the passthrough doc's shared-directory step become
  per-leaf fd passing, with assembly in jjfsd, as proposed here?
* **memfd as backing file:** Can a sealed memfd back a passthrough open, or
  must it be copied into scratch?
* **jj-daemon's cache:** How large, where, and evicted by what policy? Both
  file-based options need it.
* **Remote jj-daemon:** Is a jj-daemon on another host ever in scope? If so,
  gRPC must stay a full-speed path, not just a fallback.
* **macOS kernel path:** FUSE-T's NFS layer adds its own copies; does the
  transport between the daemons matter there at all?

## Test and Validation Plan

* **Benchmark harness:** A repeatable script for the measurements above,
  run before and after each stage, with results recorded in this doc.
* **Fallback:** Tests that a jj-daemon without the side socket, and a side
  socket that fails mid-session, leave jjfsd on gRPC with correct bytes.
* **Fd hygiene:** Fuzz the side socket with wrong tokens, missing fds,
  truncated control messages, non-regular files and writable fds; jjfsd must
  reject each without leaking an fd (count entries in `/proc/self/fd`).
* **Seals:** jjfsd refuses an unsealed memfd where it expects a sealed one.
* **Eviction:** jj-daemon unlinks a cache entry while jjfsd holds its fd; reads
  still return the right bytes.
* **Crash:** Kill either daemon during a transfer; after restart, no stale
  files remain and reads return correct bytes.
* **Equivalence:** jjfsd's conformance tests pass with each transport forced
  on.
