# Filesystem contracts for the jjfsd migration

## Summary

[jjfsd](../crates/jjfsd) runs on the unchanged [core](../crates/core_vfs).
Only tests still use the legacy dispatcher, as
[jjfsd-legacy](../crates/jjfsd-legacy), to compare the two.
Keep the existing wire schema and the same workspace state.
Use external tests to decide whether writable operations can ship.
A worker is a thread that serves FUSE requests. jjfsd runs eight by default
on Linux. One worker is a comparison setting. Every contract must hold for both.

| Review question | Recommended choice | Alternative and cost |
| --- | --- | --- |
| Who owns inode identity? | One store, and weak references to the state that each backend owns | A second owning map introduces a second retirement policy |
| Where does Linux integration live? | A standalone adapter with session, reply and backing loan ownership | Keeping it inside jjfsd couples every new transport to the daemon |
| Which CAS interface serves the workspace? | Preserve workspace-aware requests and origin paths | A blob-only client cannot convey tree paging or workspace routing |
| How do we expose mutations? | Stage edits in consumer code and require recovery evidence before enabling writes | Eager per-parent changes can lose names on failure |
| What changes on disk or on the wire? | Preserve existing formats and test both restart directions | A new format needs version negotiation and a downgrade plan |

The legacy dispatcher is core_vfs_reimpl. The target is core_vfs. The
candidate is the jjfsd build using that target: `jjfsd`. The default jjfsd
here is the one of before, now `jjfsd-legacy`, for tests only. The consumer is
jjfsd plus its transport adapter. jjfsd serves the mount and jj-daemon
owns repository operations. The inode store maps IDs to local nodes.
The object store supplies content. A backing loan lets the kernel access
a local file until the adapter can release its registration.

The call paths and trait index describe this revision. The ownership,
consumer requirements and acceptance checks describe proposed changes.

## Current call paths

* The [binary](../crates/jjfsd/src/bin/jjfsd/main.rs) owns composition and the stop.
  It shares the [startup](../crates/jjfsd/src/startup.rs) with the candidate.
  The [manifest](../crates/jjfsd/Cargo.toml) selects the legacy library.
* A Linux request enters `Dispatch` in [core_vfs_fuse](../crates/core_vfs_fuse/src/dispatch.rs),
  which calls the [adapter](../crates/core_vfs_reimpl/src/fuser_adapter.rs) of the legacy library.
  It converts kernel flags and replies into the [filesystem contract](../crates/core_vfs_reimpl/src/filesystem.rs).
  The [read-only gate](../crates/jjfsd/src/read_only.rs) controls mutation.
  The [legacy dispatcher](../crates/core_vfs_reimpl/src/vfs_core.rs) resolves handles and nodes.
* A [directory](../crates/jjfsd/src/backends/jj_directory.rs) hydrates from the object service.
  The [writable implementation](../crates/jjfsd/src/backends/jj_directory/writable.rs)
  coordinates creation and movement with the [classifier](../crates/jjfsd/src/classify.rs).
* A [file](../crates/jjfsd/src/backends/jj_file.rs) uses its original committed path and object ID for clean reads.
  [Local writes](../crates/jjfsd/src/backends/jj_file/write.rs) use staging or overlay storage.
  A [symlink](../crates/jjfsd/src/backends/jj_symlink.rs) has a target and no staging file.
* The [marker](../crates/jjfsd/src/marker.rs) serves synthetic entries.
  Keep the root marker out of object requests and snapshots.
* The [control stream](../crates/jjfsd/src/control.rs) dispatches to
  [JjControlHandler](../crates/jjfsd/src/checkout.rs) and [snapshot capture](../crates/jjfsd/src/snapshot.rs).
* The [candidate](../crates/jjfsd/src/bin/jjfsd/main.rs) mounts the target core.
  Its requests go through [ReadWrite](../crates/core_vfs_fuse/src/read_write.rs), or
  [ReadOnly](../crates/core_vfs_fuse/src/read_only.rs) with `--read-only`, and
  [MountedWorkspace](../crates/jjfsd/src/bin/jjfsd/mounted.rs) to the
  [core backends](../crates/jjfsd/src/core_backends/workspace.rs).
  [WorkspaceControl](../crates/jjfsd/src/core_backends/control.rs) answers jj-daemon, or
  [ReadOnlyControl](../crates/jjfsd/src/read_only_control.rs) with `--read-only`.

## Proposed ownership

The executable selects the dispatcher once at build time.
A portable production library owns the jj backends, state files, CAS and control handlers.
The Linux adapter owns fuser callbacks, session shutdown, request conversion,
lookup accounting, notifications, registration and revocation of backing files.
A portable caller must compile without fuser. Test that property with a separate
consumer and mount a non-jj fixture through the adapter.

The adapter calls the [target dispatcher](../crates/core_vfs/src/core_vfs/vfs_core.rs).
The dispatcher owns the [inode store](../crates/core_vfs/src/core_vfs/inode_store.rs),
[logical handles](../crates/core_vfs/src/core_vfs/logical_file_handles.rs)
and [locking](../crates/core_vfs/src/core_vfs/locking.rs).
Keep types from the [target type module](../crates/core_vfs/src/core_vfs/types/mod.rs)
at the portable boundary. Translate platform bits at entry.
Keep future native adapters separate from Linux session and cache policy.

### Signatures that change the implementation

| Legacy operation | Target contract | Required consumer behavior |
| --- | --- | --- |
| Directory lookup returns a `LookupResult` with possible `NewChild` or reports absence via `Err(NotFound)` | The backend's `lookup` returns `VfsResult<Option<InodeId>>`. The dispatcher turns `None` into `LookupResult::NotFound { can_cache }` and passes an error through | Install a complete child in the target store before returning its ID. Return `None` for a proven absent name alone |
| Directory creation hands back a backend | mknod, mkdir and symlink return InodeId | Roll back failed installations and preserve hard-link identity |
| check_move_in, remove_child_to_move, restore_child and link_child | add_child and remove_child expose individual changes | Prove two-parent publication and recovery outside the core |
| Legacy FsContext contains user, clock, extensions and runtime | Target FsContext also carries origin and inode_store | Preserve the caller origin across callbacks and invalidate the correct mount |
| File release follows the last close in the legacy dispatcher | Target release runs per logical handle | Separate per-handle cleanup from final cache eviction and backing return |
| File fsync and directory fsyncdir callbacks | Target exposes dispatcher sync operations without matching backend hooks | Verify persistence before reporting success, including failed sync |
| backing_file and backing_file_unused | No corresponding target FileBackend callbacks | Track kernel loans in the consumer and test refusal and revocation |
| as_any and as_any_mut helpers | File and directory backends extend Any, symlink has a different bound | Find typed state through weak references by inode number, without the inode lock |
| snapshot_local_file takes no context | Target passes FsContext | Capture a generation and preserve a later write across acknowledgement |
| Legacy filesystem trait covers adapter operations | Target exposes concrete methods and observers | Keep Linux types outside workspace code and avoid a second dispatcher |
| Clean reads can split into `read_fetch` and `read_fetched` | Target file reads use a single callback, called with the inode locked | Fetch before the dispatch, as in [Slow fetches](#slow-fetches) |
| The legacy dispatcher fills a read across cache windows | The target returns the byte count from one backend call | Continue across short windows until the buffer fills or the file ends. A failed fetch fails the whole read, since the kernel takes a short reply as the end of the file |
| No legacy adapter callback for extended attributes | Target `getxattr` defaults to `ENODATA` on each backend | Define attribute names in the backend and translate size queries and short buffers at the adapter |
| Legacy directories have `register_file` and `get_digest` | Target has neither | Publish through the inode store |

Keep hydration and child construction private to directory implementations.
Fetch every page into temporary state and validate continuation tokens.
Publish names and typed entries together. On failure discard the staged entries.
Keep enumeration offsets stable and preserve alias identity.
Rebind a changed cold subtree without walking it or serving its previous ID.

The [observer](../crates/core_vfs/src/core_vfs/fs_observer.rs) can see locked state.
Avoid re-entering the same inode from an event callback.
An event after edits cannot by itself supply a pre-publication journal decision.
Use the [operation context](../crates/core_vfs/src/core_vfs/op_context.rs)
for origin filtering, including changes made outside a FUSE request.

### Slow fetches

A fetch is a call to jj-daemon for the content, size or tree of an object.
`StatFile`, `ReadSymlink` and each page of `ReadTree` fail after 10 s. A content fetch
fails after 10 s without progress, and at the latest after 2 min plus 1 s
per 64 KiB of the file, or after 1 h when the size is unknown.

The backends for core_vfs end the listing of a whole directory after 1 h or
10,000 pages. The default jjfsd has no such limit.

| Request during a slow fetch | Guarantee with a free worker |
| --- | --- |
| On another file or directory | It completes. A download may wait for its turn |
| `fstat` or a cached read of the same file | It completes. An `fstat` that needs the size asks for it with a call of its own |
| A second read that needs the same bytes | It waits for the fetch that is under way and uses the result, or fails as that did |
| Checkout of another path | It completes |
| Checkout of the file being read | In the backends for core_vfs a read that waits goes on with the new content. If it holds up the checkout for 30 s, it fails with `EIO`, as does a write that waits for the content. The default jjfsd [waits for the read](vfs-integration.md#checkout-of-the-file-being-read) |

In the default jjfsd a fetch holds its worker. When every worker waits, no new
request starts until one fetch ends. One slow read does this with one worker, eight do it with eight. The
deadlines above bound the wait. Test both settings.

The backends for core_vfs download one file once, however many programs read
it. At most 8 files up to 512 KiB and 8 larger ones are downloaded at a time,
and at most 6 of the larger ones may have more than 16 MiB. The next ones wait
for their turn. So when jj-daemon stands still, a read there fails after two
deadlines, one for its turn and one for its download, and some reads of huge
files after three. A file whose size is not known yet needs one more, for the
size. The [Workspace](../crates/jjfsd/src/core_backends/workspace.rs)
states the exact bounds.

After a checkout ended the reads of a file that way, a read of it that starts
within the next second and needs jj-daemon fails with `EIO`, too. So do a write
that needs the content and, for a directory, a listing.

If 16 or more reads of one size class wait for objects that jj-daemon sends
nothing for, and no other download of that class moves, the reads queued behind
them fail with `EIO` after two call deadlines, although their own objects may be
available. jjfsd can't tell a few stuck objects from a dead link: jj-daemon is
silent in both cases.

* **Core gap:** `VfsCore::read` keeps the inode locked while the backend
  reads. A fetch there blocks `fstat`, a second reader and a checkout of
  that file. `lookup`, `getattr`, `readdir` and `readlink` hold an inode lock
  during the backend call too, so a fetch of a tree, a size or a link target
  there blocks in the same way.
* **Consumer approach:** fetch before calling the core, with no core lock
  held. Take the lock again and use the bytes if the content was not replaced
  meanwhile. Otherwise discard them.
* **Evidence:** the first two rows hold in [tests without a mount](../crates/jjfsd/src/core_backends/file/tests.rs).
  For a checkout, two questions are open. Linux keeps the
  page of a pending read locked, so a checkout that invalidates it waits for
  the read, whatever the core does. A checkout also needs a way to cancel
  the fetch.
* **What the core could offer:** a read that runs its fetch outside the
  inode lock and accepts a cancel signal.

### Listing with attributes

`readdirplus` is the FUSE request that returns names and attributes together.
The core has no such operation, so the adapter defines it. A listed name must
stay in the listing when its attributes cannot be fetched, and the names after
it must stay too. A later lookup of the name reports the error.

Legacy leaves the name out and logs a warning. Ending the batch at the failed
name is no fix: the next request starts at that name, fails, and the
[names after it are never listed](../crates/core_vfs_reimpl/tests/mount.rs).
Plain `readdir` needs no attributes and meets the contract. Use it in the
first candidate. Turn on `readdirplus` once a mounted test shows a reply that
keeps the name without attributes.

## Trait and implementation index

The index lists the production implementors in both libraries and jjfsd. Find
the others, such as test fixtures and [FakeCas](../crates/jjfsd/src/fake_cas.rs),
with `grep -rnw 'FileBackend for' crates` and the name of the trait.
The [prototype](../crates/jjfsd-prototype/src/fuse.rs) and generated tonic
code sit outside this index.
The linked declarations are the source of truth for parameter and return types.
The entries group Rust implementations by source crate and trait spelling.
The external fuser trait and the local Filesystem trait have separate rows.

### Target core

* [CasClient](../crates/core_vfs/src/core_vfs/cas/client.rs)
  * No workspace client implements this target interface.
* [Clock](../crates/core_vfs/src/core_vfs/clock.rs)
  * [RealClock in clock.rs](../crates/core_vfs/src/core_vfs/clock.rs)
* [DirectoryBackend](../crates/core_vfs/src/core_vfs/backends/directory_backend.rs)
  * [InMemoryDirectoryBackend in in_memory_directory_backend.rs](../crates/core_vfs/src/core_vfs/backends/in_memory_directory_backend.rs)
  * [DirectoryBinding in directory.rs](../crates/jjfsd/src/core_backends/directory.rs)
  * [MarkerDirectory in marker.rs](../crates/jjfsd/src/core_backends/marker.rs)
* [FileBackend](../crates/core_vfs/src/core_vfs/backends/file_backend.rs)
  * [InMemoryFile in in_memory_file.rs](../crates/core_vfs/src/core_vfs/backends/in_memory_file.rs)
  * [StaticFile in static_file.rs](../crates/core_vfs/src/core_vfs/backends/static_file.rs)
  * [FileBinding in file.rs](../crates/jjfsd/src/core_backends/file.rs)
  * [MarkerFile in marker.rs](../crates/jjfsd/src/core_backends/marker.rs)
* [FsObserver](../crates/core_vfs/src/core_vfs/fs_observer.rs)
  * No production implementor yet.
* [InodeIdAllocator](../crates/core_vfs/src/core_vfs/inode_id_allocator.rs)
  * [Arc in inode_id_allocator.rs](../crates/core_vfs/src/core_vfs/inode_id_allocator.rs)
  * [SequentialInodeIdAllocator in inode_id_allocator.rs](../crates/core_vfs/src/core_vfs/inode_id_allocator.rs)
* [SymlinkBackend](../crates/core_vfs/src/core_vfs/backends/symlink_backend.rs)
  * [InMemorySymlink in in_memory_symlink.rs](../crates/core_vfs/src/core_vfs/backends/in_memory_symlink.rs)
  * [SymlinkBinding in symlink.rs](../crates/jjfsd/src/core_backends/symlink.rs)
  * [MarkerSymlink in marker.rs](../crates/jjfsd/src/core_backends/marker.rs)
* [VfsResultExt](../crates/core_vfs/src/core_vfs/error.rs)
  * [Result in error.rs](../crates/core_vfs/src/core_vfs/error.rs)
  * Blanket implementation for Result with an error convertible to VfsError.

### Legacy core and transport

* [BackingFiles](../crates/core_vfs_fuse/src/passthrough.rs)
  * [FilesystemOperations in fuser_adapter.rs](../crates/core_vfs_reimpl/src/fuser_adapter.rs)
* [Clock](../crates/core_vfs_reimpl/src/clock.rs), the one of the target core
* [DirectoryBackend](../crates/core_vfs_reimpl/src/backends/directory_backend.rs)
  * [HydratingDirectoryBackend in hydrating_directory_backend.rs](../crates/core_vfs_reimpl/src/hydrating_directory_backend.rs)
  * [VirtualDirectory in virtual_dir.rs](../crates/core_vfs_reimpl/src/virtual_dir.rs)
* [Filesystem](../crates/core_vfs_reimpl/src/filesystem.rs)
  * [VfsCore in vfs_core.rs](../crates/core_vfs_reimpl/src/vfs_core.rs)
* [Hydrator](../crates/core_vfs_reimpl/src/hydrating_directory_backend.rs)
  * [Closure blanket implementation in hydrating_directory_backend.rs](../crates/core_vfs_reimpl/src/hydrating_directory_backend.rs)
* [InvalidationNotifier](../crates/core_vfs_reimpl/src/filesystem.rs)
  * [KernelNotifier in fuser_adapter.rs](../crates/core_vfs_reimpl/src/fuser_adapter.rs)
* [OpenSink](../crates/core_vfs_fuse/src/passthrough.rs)
  * [OpenedSink in reply.rs](../crates/core_vfs_fuse/src/reply.rs)
  * [CreatedSink in reply.rs](../crates/core_vfs_fuse/src/reply.rs)
* [Operations](../crates/core_vfs_fuse/src/operations.rs)
  * [FilesystemOperations in fuser_adapter.rs](../crates/core_vfs_reimpl/src/fuser_adapter.rs)
  * [ReadOnly in read_only.rs](../crates/core_vfs_fuse/src/read_only.rs), for every ReadOperations
  * [ReadWrite in read_write.rs](../crates/core_vfs_fuse/src/read_write.rs), for every WriteOperations
* [ReadOperations](../crates/core_vfs_fuse/src/read_only.rs)
  * [VfsCore of the target core in read_only.rs](../crates/core_vfs_fuse/src/read_only.rs)
  * [MountedWorkspace in mounted.rs](../crates/jjfsd/src/bin/jjfsd/mounted.rs)
* [WriteOperations](../crates/core_vfs_fuse/src/read_write.rs)
  * [MountedWorkspace in mounted.rs](../crates/jjfsd/src/bin/jjfsd/mounted.rs)
* [fuser::Filesystem](../crates/core_vfs_fuse/src/dispatch.rs)
  * [Dispatch in dispatch.rs](../crates/core_vfs_fuse/src/dispatch.rs)

### Daemon

* [CasClient](../crates/jjfsd/src/cas.rs)
  * [GrpcCasClient in cas_grpc.rs](../crates/jjfsd/src/cas_grpc.rs)
* [ChildFactory](../crates/core_vfs_reimpl/src/virtual_dir.rs)
  * [JjChildFactory in jj_directory.rs](../crates/jjfsd/src/backends/jj_directory.rs)
  * [ReadOnlyFactory in marker.rs](../crates/jjfsd/src/marker.rs)
* [ControlHandler](../crates/jjfsd/src/control.rs)
  * [JjControlHandler in checkout.rs](../crates/jjfsd/src/checkout.rs)
  * [ReadOnlyControl in read_only_control.rs](../crates/jjfsd/src/read_only_control.rs)
* [DirectoryBackend](../crates/core_vfs_reimpl/src/backends/directory_backend.rs)
  * [JjDirectory in writable.rs](../crates/jjfsd/src/backends/jj_directory/writable.rs)
  * [ReadOnlyDirectory in marker.rs](../crates/jjfsd/src/marker.rs)
* [FileBackend](../crates/core_vfs_reimpl/src/backends/file_backend.rs)
  * [JjFile in jj_file.rs](../crates/jjfsd/src/backends/jj_file.rs)
  * [MarkerFile in marker.rs](../crates/jjfsd/src/marker.rs)
* [Filesystem](../crates/core_vfs_reimpl/src/filesystem.rs)
  * [GatedFilesystem in read_only.rs](../crates/jjfsd/src/read_only.rs)
* [Hydrator](../crates/core_vfs_reimpl/src/hydrating_directory_backend.rs)
  * [JjHydrator in jj_directory.rs](../crates/jjfsd/src/backends/jj_directory.rs)
  * [MarkerHydrator in marker.rs](../crates/jjfsd/src/marker.rs)
* [Nodes, MergeNodes and Reachable](../crates/jjfsd/src/nodes.rs)
  * [LockedNodes in locked.rs](../crates/jjfsd/src/backends/locked.rs)
* [SymlinkBackend](../crates/core_vfs_reimpl/src/backends/symlink_backend.rs)
  * [JjSymlink in jj_symlink.rs](../crates/jjfsd/src/backends/jj_symlink.rs)
  * [MarkerSymlink in marker.rs](../crates/jjfsd/src/marker.rs)
* [TreeSource](../crates/jjfsd/src/checkout.rs)
  * [DaemonTrees in checkout.rs](../crates/jjfsd/src/checkout.rs)

## Daemon and object protocol

The [schema](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto) defines
the wire messages. Review it together with the [client](../crates/jjfsd/src/cas_grpc.rs)
and the two Services implementations in the jj fork at the
[CI revision](../ci/jj-fork-rev), in daemon/src/vfs/objects.rs and daemon/src/vfs/control.rs.
Keep the generated bindings derived from the schema.

| RPC | Direction | Caller and invariant |
| --- | --- | --- |
| Hello | Unary | Startup and reconnect negotiate major before attach. Reject incompatible major versions |
| ListWorkspaces | Unary | Startup requests one workspace. Verify the full reference even when an older server returns all entries |
| ReadTree | Unary per page | Hydration follows opaque tokens for the same tree and preserves byte order across pages |
| StatFile | Unary | Clean getattr requests missing size with workspace, origin path and file ID |
| ReadFile | Server stream | Clean reads receive contiguous ordered chunks up to 1 MiB and stop at EOF |
| WriteFile | Client stream | Snapshot sends a header and file content for the current path, then receives the object ID |
| ReadSymlink | Unary | Resolve a missing inline target by origin path and ID |
| WriteSymlink | Unary | Snapshot stores a target for its current path and receives the ID |
| Control | Bidirectional | One stream per attached workspace, one daemon request outstanding, one correlated reply |

The eight calls other than Control are idempotent, `WriteFile` and
`WriteSymlink` because the content determines the ID. Control is a separate stream. Preserve full workspace identity.
An object ID names bytes. The origin path can also govern routing or access.
A local rename changes the destination of a write while a clean read retains its origin.
The core CAS trait has read_blob, read_symlink, write_symlink and fsync.
Its ID-based operations omit workspace, origin, tree pagination and control traffic.
Keep jjfsd's object client as the backend dependency. Require a concrete use case
and a durability guarantee before adding an adapter to the smaller trait.

### Content descriptors and fetch failures

`OpenContent` travels over a separate local socket. It carries the file
identity. The client uses size to set a deadline. The server can send
pending messages before returning a read-only descriptor with its size,
a request to use `ReadFile`, or an error. A broken frame can
fall back to streaming. A response timeout fails the read. Keep this
descriptor distinct from a FUSE backing registration and a logical handle.
Exercise both [descriptor delivery](../crates/jjfsd/tests/grpc_content.rs)
and [consumer reads](../crates/jjfsd/tests/read_content.rs).

### Fetch policy

The [client](../crates/jjfsd/src/cas_grpc.rs) follows this policy for every
fetch. The tests of the [calls](../crates/jjfsd/tests/grpc_cas.rs) and of
[OpenContent](../crates/jjfsd/tests/grpc_content.rs) cover each RPC with
the statuses below. The wire fields are unchanged and the rule holds with old and
new servers.

Once a parent lists a name, failure to obtain its bytes, size, symlink target or
subtree must never turn that name into a negative lookup. Apply the rule
to `ReadFile`, `OpenContent`, `StatFile`, `ReadSymlink` and `ReadTree`.
Keep the cause in the portable error and logs. Render it at the transport.

| Observation | Portable kind | Linux result | Errno override |
| --- | --- | --- | --- |
| Parent lookup proves the name absent | `NotFound` | `ENOENT` | None |
| `NOT_FOUND` for a referenced object | `DataLoss` | `EIO` | None |
| `DATA_LOSS` for a corrupt object or a digest mismatch | `DataLoss` | `EIO` | None |
| `ReadFile` reply shorter or longer than asked | `DataLoss` | `EIO` | None |
| `INVALID_ARGUMENT` | `Internal` | `EIO` | None |
| `UNAVAILABLE` or a broken connection | `Unavailable` | `EIO` | None |
| `DEADLINE_EXCEEDED` or a missed local deadline | `DeadlineExceeded` | `EIO` | Yes, the default is `ETIMEDOUT` |
| `FAILED_PRECONDITION` after Hello, such as an unknown workspace | `FailedPrecondition` | `EIO` | Yes, the default is `EINVAL` |
| `PERMISSION_DENIED`, `UNAUTHENTICATED`, `RESOURCE_EXHAUSTED` or any other status | `Internal` with the original status in the message | `EIO` | None |

Where the last column says yes, call `with_errno(libc::EIO)`. The portable
kind stays as it is.

#### What jj-daemon reports today

At the CI revision, `backend_status` in daemon/src/vfs/objects.rs sends
`NOT_FOUND` for a missing object, `INVALID_ARGUMENT` for an ID of the wrong
length and `INTERNAL` for every other backend error. A corrupt object and a
jj-server that refuses connections look the same to jjfsd. `UNAVAILABLE` comes
from jj-daemon itself: a content download stalls, its content cache is missing
or can't be opened, read or written, an upload gets no turn, or no slot for a
large one, within 5 s, or no thread, or jj-daemon is stopping.

The split needs a change in the jj fork: `UNAVAILABLE` for an unreachable
jj-server and for an object that may appear later, `DATA_LOSS` for a corrupt
object. Until it lands, and with every older jj-daemon, an `INTERNAL` status
can be a short outage. It must never cause a permanent failure.

#### Retry after a failure

| Failed fetch | Today | Target |
| --- | --- | --- |
| File content | Every read that needs a fetch fails for 1 s with the same error, then the next one fetches again | The same |
| Size, symlink target, or content of the wrong length | Not remembered. The next call asks again | The same |
| Tree, `Unavailable` or `DeadlineExceeded` | Fails for 1 s, then the next call fetches again | The same |
| Tree, any other kind | Legacy: fails until a checkout updates the directory or jjfsd restarts. The backends for core_vfs meet the target | Fails for 1 s, then the next call fetches again |
| Tree, for entries that a changed file of another kind has hidden (default jjfsd) | Calls about other names go on without them, and read the tree again after 1 s, or after as long as the failed read took if that is more. Calls that need them ask at once, and so does every call while a `.gitignore` is among them, as its rules are about the other names | The same |

The 1 s matters because Linux repeats a failed page read at once. Without it,
one failed `read` waits for two fetches.

A retry reads the whole listing again, from its first page. So a failing tree
costs at most one whole listing per second for each directory in use, not one call.
A failed fetch must change nothing else: the file keeps its cached window,
its descriptor and its way of reading.

A checkout that cannot fetch a retained subtree must fail before publication.

#### Cases to test

1. A listed file has no known size and `StatFile` fails. The listing shows the
   name and lookup returns `EIO`. Lookup succeeds once the object is back.
2. A listed file has a known size and its content is missing. Open succeeds
   and read returns `EIO`.
3. A directory's tree is missing on an old jj-daemon, which reports
   `NOT_FOUND`. The object appears and jjfsd reconnects. The same tree ID is
   served without a restart. The default jjfsd needs a checkout first, also one
   to the same tree: a reconnect is not enough.
4. Both metadata and buffered reads report the failure. Buffered reads can
   hide the original errno.

### Control stream preconditions

Decide `ENOTDIR`, `EISDIR` and `ENOTEMPTY` from the local tree.
Refuse startup on a failed Hello precondition. Align decoding limits for
large trees and snapshots. Keep object reads independent of the daemon
workspace lock while jjfsd captures a snapshot.

### Control stream ordering

1. Negotiate Hello and send ControlAttach with the served root.
2. Apply Settings before serving requests. Preserve ignore precedence and marker policy.
3. Allow WorkspaceDirty without a request. Keep it separate from correlated replies.
4. Answer SnapshotRequest with SnapshotResult or ControlError using the same request ID.
5. Answer CheckoutRequest with CheckoutDone or ControlError. Preserve paths requested for retention.
6. On disconnect invalidate outstanding requests, negotiate again and attach with the served root.
7. Preserve unsaved bytes on failed preconditions so users can copy them out.

A reconnect is visible to commands. A command that needs a snapshot fails with
`VFS_NOT_ATTACHED` from the end of the old session until the new one is
registered. On an attach, jj-daemon [closes the old session](https://github.com/pashadia/jj/blob/90a37a95bada76b697d8eddf469608e9a01bdcc2/daemon/src/vfs/control.rs#L682),
[waits for the command lock](https://github.com/pashadia/jj/blob/90a37a95bada76b697d8eddf469608e9a01bdcc2/daemon/src/vfs/flow.rs#L1667)
to reconcile the served root, releases it and only then
[registers the session](https://github.com/pashadia/jj/blob/90a37a95bada76b697d8eddf469608e9a01bdcc2/daemon/src/vfs/control.rs#L706).
A command that takes the lock before or after the reconcile finds no mount.
It changes nothing and can be run again. No daemon test covers this window.

At shutdown, test both a prompt acknowledgement and a missing reply.
The [shutdown loop](../crates/jjfsd/src/settling.rs) can exit when writes
settle. Check elapsed time and pending work if it waits the full interval.
jjfsd reserves `.jj` at the root. Test daemon rejection of snapshot paths
containing `.git` or `.jj` separately. The default jjfsd reports files
under `.git`, and jj-daemon then refuses the whole snapshot. Skipping them in
jj-daemon would delete them, because jjfsd retires every entry that a snapshot
saw. So the core_vfs backend treats what is made at or below such a name as
ignored, [whatever the rules and the tree say](../crates/jjfsd/tests/core_state_directory/rules.rs).
A changed file that the tree has below such a name is not reported either. It
[stays through a checkout](../crates/jjfsd/src/core_backends/checkout/tests/reserved.rs).

## Persistence and failure review

| Authority | Existing representation | Required check |
| --- | --- | --- |
| [Overlay index](../crates/jjfsd/src/overlay_index.rs) | Versioned set, link, rm, mv and del records | Replay in order, retain shared byte identity and refuse newer versions |
| [Overlay](../crates/jjfsd/src/overlay.rs) | Data files and workspace generation. Backends track entry generations and the classifier tracks holds | Preserve backing bytes during promotion, checkout and restart |
| [Manifest](../crates/jjfsd/src/manifest.rs) | Replaced walk result and appended origins | Keep newer staging bytes and recover unseen changes |
| [Clean times](../crates/jjfsd/src/clean_times.rs) | Remembered timestamps for clean entries | Reopen and compare mtimes after unchanged checkout |
| [Snapshot](../crates/jjfsd/src/snapshot.rs) | Captured objects and base root | Report the generation at the start of the walk and retire nothing |
| [Checkout](../crates/jjfsd/src/checkout.rs) | Served root, retained paths and invalidations | Publish only a plan that still matches what it read. Prepare it again after a concurrent change |

A successful write to the journal and a successful sync have different crash guarantees.
The index loader skips unparseable lines, including a torn tail. Unclaimed data needs recovery.
An origin record for a symlink describes creation and can predate a rename.
Do not infer the final name from that record alone.
Exercise both process death and failed persistence before claiming durability.
Run legacy to candidate to legacy with isolated copies. A legacy `lost-*`
directory or an `origins` record alone proves nothing about recovered bytes.
Verify the exact edit and its path after a crash and a clean stop. Record
edits recovered outside the mounted tree separately from successful replay.
The directory layout belongs to the legacy reader. Require compatibility
with existing state without imposing that layout on every future writer.

### Failed overwrite scenario

1. A/src names inode 12 and B/dst names inode 13.
2. Fail insertion on B after both removals. Check that neither original
   name, parent link, alias nor byte sequence changes on error.
3. Kill the process at every step. For ignored names a restart must show the
   whole old state or the whole new state.
4. No jjfsd that takes changes may ship before this holds.

Step 3 does not cover tracked names. Crash safety for their renames and
deletions comes after the migration. Until then a crash has the same result as
in legacy:

| Rename in legacy | State after a crash |
| --- | --- |
| Ignored file over another ignored file | One index record moves the source and replaces the destination, so a restart shows the old state or the new one |
| Tracked file | No record. The old name returns with the committed content. An edit made before the rename is in a `lost-*` directory |

A deleted tracked file returns with its committed content too.

The candidate has the same limit, but loses sight of no edit. A new or edited
file has a record, and one index line moves it. So after a crash the edit is at
the old name or at the new one, never in `lost-*` and never at neither. The old
name also returns with the committed content if the line was written. An
editor's save, which renames a new file over a tracked one, is old or new as a
whole.

The first row holds when the process dies, not after a power loss. The index
line is not synced, and the replaced bytes are deleted right after it. If the
disk keeps the deletion but not the line, the rename is undone and the target
name is gone: the new bytes are back at their old name, and the replaced ones
are lost. A program that syncs the file, renames it and then syncs the directory
is safe once that last sync returns: `fsyncdir` syncs the index. An exchange
deletes no bytes. There a power loss can cost only the last index lines.

The core removes both names before it adds one and does not undo this on an
error. A [test prototype](../crates/jjfsd/tests/core_namespace_contract.rs)
shows that the consumer can meet steps 2 and 3 for ignored entries with the
unchanged core.

### Concurrent capture scenario

1. Pin file F at generation 7 and record the served root.
2. Upload that version outside the workspace gate.
3. Permit a writer to stage generation 8 while the upload waits.
4. Return generation 7 in the snapshot result. Snapshotting clears nothing.
5. After committing, jj-daemon requests checkout with `keep_entries_after_gen`
   set to 7. Retire the changes up to generation 7. Keep generation 8 dirty
   and readable through the original handle.
6. Capture generation 8 on the next walk and inspect the recovered state after restart.

## Evidence required before changing defaults

* Compare the same range, mode, symlink and hard-link fixtures under both builds. Test errors and crash recovery against the contracts here, since legacy differs.
* Bind each run to the selected dispatcher. Reject silent fallback, skips and empty test groups.
* Fail create after allocation but before open. Check visibility and retirement.
* Append at the current end despite a stale offset. Reject directory cycles and nonempty directory replacement without edits. Check rename flags on two names of one inode.
* Inject sync errors before acknowledgement and release two handles in both orders.
* Exercise kernel acceptance and refusal for open and create, with outstanding loans at checkout.
* Check cold subtree replacement, namespace edits during capture and stale checkout retries.
* Run the pinned daemon, crash replay and upgrade and downgrade workflows on real mounts.
* Compare mounted latency, throughput and peak memory on identical trees and worker counts. Block the switch until budgets are agreed and met.
* Keep worker tuning and legacy removal separate from the dispatcher switch.
