# Integrating jjfsd with core_vfs

## Summary

Keep workspace behavior in the [jjfsd library](../crates/jjfsd/src/lib.rs).
Build two binaries from it, each in its own small crate: one with the legacy
dispatcher, one with core_vfs. Each crate connects the library to a transport
and holds nothing else. Extract the Linux FUSE code into a reusable adapter
that can serve any compatible backend.
Use the public API of [core_vfs](../crates/core_vfs/src/core_vfs/mod.rs)
for the inode graph, logical handles and filesystem operations.

The [filesystem contracts](vfs-contracts.md) map the traits, implementations
and daemon calls that cross this boundary.
The [system design](design.md) assigns version control to jj-daemon.
The integration question is how a filesystem request and a workspace command
can see the same files while jjfsd moves from a store-wide lock to inode locks.
jjfsd owns local edits and lazy materialization. Object IDs are opaque and
backend-minted. Keep repository operations behind the daemon boundary so
another version-control backend can implement the object and control contracts.
Four decisions need review.

| Question | Proposed choice | Cost or alternative |
| --- | --- | --- |
| Where should the transport boundary sit? | One optional Linux adapter and a FUSE-free jjfsd library | A separate backend crate enforces isolation at the cost of another public interface |
| How can control operations access concrete backends? | Look up the typed state by inode number, through weak references | An owning registry would need its own eviction and rollback rules |
| When can a writable operation ship? | After its failure and restart guarantees pass through the public core API | Keep the entire mount on the legacy dispatcher if one operation fails its proof |
| How is the dispatcher selected? | Two binaries during the migration, one per dispatcher. In the end one, still named `jjfsd` | Cargo features would let one build contain both or neither |

The project does not change core_vfs. Where the core lacks a guarantee, this
design names the gap, what jjfsd does about it, the evidence, and what the
core could offer.

The legacy binary uses core_vfs_reimpl and stays the default.
The candidate binary uses core_vfs for the entire mount. Keep writable
mounts on the default until every required operation passes. The
candidate, [jjfsd-core-vfs](../crates/jjfsd-core-vfs/src/main.rs), takes
changes too, and mounts read-only with `--read-only`. Extracting the adapter alone leaves
the legacy store lock in place. Asking for core hooks first would commit
maintainers to an API before a consumer demonstrates the need.

## Current implementation

The [package manifest](../crates/jjfsd/Cargo.toml) depends on fuser and
[core_vfs_reimpl](../crates/core_vfs_reimpl/README.md), which mounts through
[core_vfs_fuse](../crates/core_vfs_fuse/src/lib.rs). The [adapter](../crates/core_vfs_reimpl/src/fuser_adapter.rs) calls
the [Filesystem trait](../crates/core_vfs_reimpl/src/filesystem.rs) through
the [read-only gate](../crates/jjfsd/src/read_only.rs). The
[dispatcher](../crates/core_vfs_reimpl/src/vfs_core.rs) resolves nodes and handles.

[Snapshot capture](../crates/jjfsd/src/snapshot.rs) and
[checkout](../crates/jjfsd/src/checkout.rs) reach the nodes through
[traits](../crates/jjfsd/src/nodes.rs) that any dispatcher's nodes can
implement. Today only the [locked legacy store](../crates/jjfsd/src/backends/locked.rs)
does, with downcasts. There, checkout reads the
required trees and merges in place under the store lock. A failed tree
read leaves the previous view intact. Inode locks alone cannot preserve that
guarantee across two directory visits.

The first candidate still serializes namespace edits. Claim no speedup
until matching mounted workloads show one.

## Proposed dependency graph

Arrows point from a consumer to its dependency. Each binary is a crate of its
own. The dashed boxes go away with the legacy dispatcher.

<!-- Mermaid uses the repository palette. Keep the two binaries distinct. -->
```mermaid
%%{init: {"themeVariables": {"fontSize": "13px"}, "flowchart": {"curve": "basis", "nodeSpacing": 20, "rankSpacing": 34, "padding": 10}}}%%
flowchart TD
    classDef daemon fill:#4051B5,stroke:#6C7EE1,color:#fff,stroke-width:1.5px,rx:10,ry:10;
    classDef entry fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef api fill:#2F9FDF24,stroke:#2F9FDF,stroke-width:1.5px,rx:10,ry:10;
    Bin["candidate binary"]:::daemon --> Fuse["core_vfs_fuse"]:::entry
    Bin --> Lib["jjfsd library"]:::daemon
    Old["legacy binary"]:::daemon --> Lib
    Old --> Reimpl["core_vfs_reimpl"]:::api
    Fuse --> Core["core_vfs"]:::api
    Lib --> Core
    Lib --> Proto["jjfsd-proto"]:::api
    linkStyle default stroke:#4C7BD9,stroke-width:1.5px;
    style Old stroke-dasharray:5 4;
    style Reimpl stroke-dasharray:5 4;
```

* **core_vfs** owns the [inode store](../crates/core_vfs/src/core_vfs/inode_store.rs),
  [lock ordering](../crates/core_vfs/src/core_vfs/locking.rs) and
  [logical handles](../crates/core_vfs/src/core_vfs/logical_file_handles.rs).
  The [dispatcher](../crates/core_vfs/src/core_vfs/vfs_core.rs) decides generic
  operation semantics. It has no dependency on jjfsd.
* **core_vfs_fuse** owns the session, kernel replies, lookup accounting,
  platform flags, cache invalidation and backing registrations. Its tests
  must mount a fixture with no jj dependencies. `Session::unmount` consumes the
  session. When it fails it can't be tried again: the mount is served until
  the process exits, and then a dead mount is left.
* **jjfsd** owns production backends, object access, classification, staging,
  snapshots and checkout. Each binary crate selects its adapter and owns shutdown.
  A non-FUSE caller should use the same library to exercise a workspace.
* **jjfsd-proto** defines the [daemon interface](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto).
  Keep transport handles and local inode numbers out of that interface.

### Two binaries and other consumers

Cargo features do not select the dispatcher. Each binary crate depends on
exactly one, so a build cannot select both or neither by mistake. The
candidate serves what an earlier jjfsd left in the state directory. Files can
change on it, and files, directories and symlinks can be made, removed, renamed
and linked. A snapshot reports that, and a checkout brings another tree. With
`--read-only` it serves the committed tree alone: it refuses a checkout to
another tree, and does not start on a state directory with unsaved changes or
ignored files. A stop [settles](../crates/jjfsd/src/settling.rs) as in the default
jjfsd. The kernel keeps names, attributes and pages as with the default jjfsd,
and is told of each change that it did not ask for. When jjfsd cannot take what a
program stored through a mapping, on a full disk, say, others may see that data
for a while although jjfsd does not have it. It goes when the kernel needs the
memory or a checkout replaces the file. The data of a refused write can be seen
as long as a program has the file open for reading and writing. The mount is
read-only while jj-daemon has another version of jj-lib. The target is a library
that depends on neither fuser nor the legacy crate. Today it depends on both, and
the shared start-up code returns the legacy error type. So review alone keeps a
candidate off the legacy code.

| Crate | Contents |
| --- | --- |
| Legacy binary | Session wiring, what a stop settles, and the legacy bindings of the backends |
| Candidate binary | The same wiring with core_vfs_fuse |
| jjfsd library | The [start-up](../crates/jjfsd/src/startup.rs) that both share: command line, telemetry, connection to jj-daemon, state directory and signals. Also state logic, object access, control handlers and the core_vfs bindings of the backends |

This moves the current [main.rs](../crates/jjfsd/src/main.rs) and the legacy
bindings, with their tests, out of the library's package. Do it in a change of
its own that keeps the behavior and the name of the shipped binary. [The switch](#the-switch)
says when the legacy crate goes.

Prove the boundary with a third, test-only consumer that uses no FUSE.
Construct a workspace from an object client, identity, state directory and
change sink. Resolve a child, read a range, then request snapshot capture
against that same graph. Check its Cargo dependency tree for absence of
fuser, the adapter and the legacy crate. Two tests read without FUSE today,
one [in jjfsd](../crates/jjfsd/tests/without_a_mount.rs) and one [in the
transport](../crates/core_vfs_fuse/tests/without_fuse.rs). The snapshot and the check of the
dependency tree are still missing.

### Other transports

A provider translates names, caller identity, operation origin, access
intent, cancellation and errors at entry. Return stable inode and handle
identities, attributes, bytes and change events. Keep object IDs opaque.
A provider must reject an unrepresentable name or ambiguous case collision
before publishing either entry. Keep each original spelling for round trips.

| Provider | Mapping to the shared operations | Decisions before support |
| --- | --- | --- |
| Linux FUSE | Map request credentials and names to lookup, open, read, write and release. Translate kernel interrupts and invalidate dentries and inode data. | Negotiate cache and backing capabilities per session. |
| macOS FUSE | Reuse callback translation where the ABI permits. Convert host flags and check volume case and normalization rules. | Verify interruption, cache eviction and available notifications on the chosen implementation. |
| Native macOS | Map provider item IDs and versions to stable objects, enumeration to directory reads, materialization to range reads and edits to guarded mutations. | Choose a provider API, identity mapping, cancellation and change delivery model. |
| Native Windows | Map UTF-16 paths and security principals at entry. Map enumeration, placeholder reads, rename and close to the same graph. | Choose a provider and define reserved names, case rules, access checks, sharing and delete-on-close semantics. |

Keep a provider request ID until completion. Cancel work before publication
or finish an accepted mutation once and report its outcome. An operation
origin tracks provenance and supplies no cancellation mechanism. Disable
a cache or backing optimization when the provider lacks a safe equivalent.
Reject operations whose semantics cannot be preserved.

A FUSE-free build on Linux leaves OS dependencies to address. The core
uses [Unix path bytes](../crates/core_vfs/src/core_vfs/path_utils.rs),
[host flags](../crates/core_vfs/src/core_vfs/types/flags.rs) and
[numeric credentials](../crates/core_vfs/src/core_vfs/user_context.rs).
The daemon uses [Unix sockets and peer checks](../crates/jjfsd/src/cas_grpc.rs)
and [descriptor-based storage](../crates/jjfsd/src/overlay.rs). Native
support needs platform builds and equivalent security and storage contracts.
The adapter owner verifies platform bindings and cache invalidation.
The jjfsd owner supplies equivalent storage and peer authentication.
Core portability changes require review from the core maintainers.
Keep a platform blocked while its core dependencies cannot build.

### A listed child whose data is missing

Apply the [fetch policy](vfs-contracts.md#fetch-policy)
before transport conversion. Test a listed file whose object disappears.
The Linux read must fail with `EIO` and leave the name visible. An absent
name still returns `ENOENT`. Test tree retry according to the directory
cache rules before claiming recovery.

## From interfaces to production objects

The links give the exact method signatures. The right column describes
what the production implementation must supply when bound to the target.

| Interface | Implementor or caller | Integration obligation |
| --- | --- | --- |
| [DirectoryBackend](../crates/core_vfs/src/core_vfs/backends/directory_backend.rs) | [JjDirectory](../crates/jjfsd/src/backends/jj_directory/writable.rs) and [JjHydrator](../crates/jjfsd/src/backends/jj_directory.rs) | Install a complete child in the store before returning its ID. Keep cold subtrees lazy. |
| [FileBackend](../crates/core_vfs/src/core_vfs/backends/file_backend.rs) | [JjFile](../crates/jjfsd/src/backends/jj_file.rs) | Retain object identity, attributes and staged generations. Separate handle cleanup from final release. |
| [SymlinkBackend](../crates/core_vfs/src/core_vfs/backends/symlink_backend.rs) | [JjSymlink](../crates/jjfsd/src/backends/jj_symlink.rs) | Preserve target bytes and recovery records without allocating a file staging area. |
| Backend traits for synthetic nodes | [ReadOnlyDirectory, MarkerFile and MarkerSymlink](../crates/jjfsd/src/marker.rs) | Preserve root discovery, reject mutation and exclude these nodes from snapshots. |
| [FsObserver](../crates/core_vfs/src/core_vfs/fs_observer.rs) | Consumer callbacks registered at composition time | Preserve operation origin and respect locks held at the callback. Identify which errors reach the caller. |
| [CasClient in jjfsd](../crates/jjfsd/src/cas.rs) | [GrpcCasClient](../crates/jjfsd/src/cas_grpc.rs) and [FakeCas](../crates/jjfsd/src/fake_cas.rs) | Keep workspace, origin path, object ID and paging semantics on each read. |
| [ControlHandler](../crates/jjfsd/src/control.rs) | [JjControlHandler](../crates/jjfsd/src/checkout.rs) | Coordinate root changes and capture with the same graph that serves the mount. |

Keep the existing object client behind the production backends. The
[core CAS interface](../crates/core_vfs/src/core_vfs/cas/client.rs)
[cannot express its requests](vfs-contracts.md#daemon-and-object-protocol).

Keep the [classifier](../crates/jjfsd/src/classify.rs) in the workspace
library. It decides which names belong to the ignored-file overlay. The
adapter can ask whether a file can be lent to the kernel without knowing
how a pattern matched. The core can manage links without interpreting a
repository path, a commit or a rule file.

### Publishing a child

The legacy lookup can hand a new backend to its caller. The target lookup
returns an optional inode ID. That difference moves installation into the
production directory path.

1. Read the directory pages against a fixed tree ID. Reject a repeated token.
2. Stage names and backend state. Check that the directory still has that base.
3. Reserve an existing ID for an alias. Never lock a lower-numbered child
   from a parent callback. Stage alias updates under ordered locks before
   dispatch or reject the operation. Allocate a fresh ID for a new object.
4. Classify each name under the parent lock before making the child visible.
5. Install the child in the store before returning its ID. On failure roll
   back unexposed allocations and preserve the previous directory view.
6. On retry verify that enumeration and lookup agree on identity and type.

Plain `readdir` needs stable IDs but does not consult the inode store.
Reserve IDs and keep subtrees cold. Install an inode before lookup returns
it. Defer `readdirplus` until the adapter can materialize attributes and
balance references for accepted entries on forget.

### Retiring an inode

If every inode stays until the mount ends, memory grows with every path ever
visited. A crawler over a large tree would never give anything back.

* **What goes:** the jjfsd library [retires](../crates/jjfsd/src/core_backends/retire.rs)
  an inode when the kernel holds no reference to it, no handle is open, and
  its directory can make the same node again from the tree. A directory takes
  its listing along, after the last inode below it has gone.
* **What was removed goes, too,** and its bytes with it, once the kernel has
  forgotten it and the last handle is closed. Until then a program may still
  open what it has just looked up. The bytes go only after the index has the
  removal and is synced, so a crash never finds a record without its bytes. If
  the disk refuses that, a later turn tries again.
* **At a stop** the kernel gives no references back. Once the mount is gone for
  certain, jjfsd deletes the bytes of everything that was removed. If the stop
  is cut short, it deletes nothing, and the next start puts those bytes in
  `lost-*`.
* **What stays:** whatever memory alone knows: a file, directory or symlink
  that was changed, made or removed since the tree, and every directory above
  it. Each state names the entry it can be made from again, or nothing, and a
  new field does not compile there until somebody has decided about it. The
  root and the nodes of the `.jj` marker stay, too.
* **Who counts:** a lookup, and each request that makes a new name, counts the
  reference it is about to give while it holds the guard of the workspace. The
  adapter reports how many the kernel has given back. So an answer on its way
  keeps its inode, and so does a lookup that waits for jj-daemon.
* **Who removes:** one job on the blocking threads of the runtime. It checks
  every condition again under the exclusive guard, a bounded number at a
  time.
* **When:** only the kernel decides, by forgetting. While it has memory to
  spare it forgets nothing, and jjfsd keeps what the kernel keeps: about
  1.3 KB for each file seen, measured with 200,000 files, which makes 1.3 GB
  for a million. No limit of jjfsd ends that growth, only memory pressure
  where the cache of the kernel is accounted. A cgroup limit on jjfsd alone
  puts none on the cache that other programs filled.
* **What the system sees:** the allocator keeps what jjfsd frees and uses it
  again. The resident memory stays near its peak and stops growing.
* **Core gap:** the [inode store](../crates/core_vfs/src/core_vfs/inode_store.rs)
  documents removal as safe only before the kernel has seen an inode. The
  conditions above are what makes it safe later. A documented way to evict an
  unreferenced inode would belong in the core.

**Inode numbers can change.** An inode that goes gives its number back to the
listing of its directory. The file has the same number again as long as that
listing stays in memory. Once the directory has gone, too, its files get new
numbers, as after a restart of jjfsd. A number is never used for another file.

| Who | What it sees |
| :--- | :--- |
| A program with the file open, or with a working directory in or below the directory | No change: the kernel holds the inode and every directory above it |
| `tail -F`, which compares numbers by name | Takes the file for a new one and may print it again |
| Git, whose index stores numbers | Compares the content of the file once more |
| Backup and sync tools that remember numbers between runs | May treat the file as moved or new |
| Builds that compare times | No change: the [times](../crates/jjfsd/src/clean_times.rs) are kept apart from inodes |

What stays for each file seen is the record of its time, for at most a million
files. The entry in its directory's listing stays as long as the directory.

Two kinds of inode stay in memory after a checkout, although the kernel has
forgotten them. That costs memory and loses nothing:

* a file that was changed here once, also after a checkout has committed or
  replaced the change
* a directory that has shown its times and whose names a checkout changed. It
  then shows a new `mtime` and `ctime` with the `atime` from before, as with the
  default jjfsd. Only one time is stored, so the directory could not be made
  again as it is.

### Typed access

Each backend owns its state. [InodeStates](../crates/jjfsd/src/core_backends/inode_states.rs)
finds that state by inode number through weak references, without the inode
lock, and only for an inode that the store has. A [locked observer view](../crates/core_vfs/src/core_vfs/fs_observer.rs)
can inspect `BackendMut` during its callback. Keep control walks separate
from observers. A detached inode may still serve an open handle.

Take the lock of the index for one map access, never while calling the store
or waiting for I/O. An entry goes away with its backend, also after a failed
publication. Avoid a second owning graph.

### Closing one of two handles

A clean read can use a descriptor lent by jj-daemon over the content
socket. Its lifetime differs from both an application handle and a kernel
backing registration. Test the streamed fallback and the descriptor path
with two readers. The [legacy read path](../crates/jjfsd/src/backends/jj_file.rs)
releases its lock during most content fetches. The candidate keeps that
property by [fetching before dispatch](#a-stalled-object-read).

The target dispatcher calls the backend once per read, so the consumer
[fills a read across cache windows](vfs-contracts.md#signatures-that-change-the-implementation).
Test a read spanning two windows and a second read spanning EOF.

The target calls the file backend on each release. The legacy file uses
release for work that belongs to the last close. Forwarding each callback
unchanged could reclaim state that a second handle still uses.

1. Open a file twice. Give each open its own logical handle. The core finds
   a handle by its ID alone, so releasing file A's handle on file B runs B's
   cleanup. Record the inode of each handle at open. Check the pair in one
   place, before dispatch, for every transport.
2. Keep any active kernel backing registration consistent across both opens.
3. Close the first handle and release its per-open resources.
4. Read through the second handle, then close it.
5. Reclaim shared resources once outstanding kernel references permit it.

A mapping can survive descriptor close. Keep tracked passthrough disabled.
The current loans cover ignored overlay files. Keep uncertain loans pinned
for the mount lifetime and retain recovery evidence across restart. Block
promotion or replacement that cannot account for later mapped writes.
Descriptor close and a timestamp comparison cannot establish that safety.

## Operations outside the core API

The target exposes a concrete `VfsCore`. Keep filesystem semantics there
and prove the following consumer obligations before enabling a mount.

| Legacy operation or hook | Proposed owner and proof |
| --- | --- |
| `create` | The consumer must isolate `mknod` plus `open` and reverse every effect of a failed open before another lookup can observe it. |
| `append` | Derive the end offset at write time under the same exclusion as the write, including truncation and other handles. |
| `flush`, `statfs` | The adapter maps flush separately from sync and last close. Supply filesystem statistics from the backing store policy. |
| `readdirplus`, `forget` | The adapter combines entries and attributes, tracks acknowledged lookups and handles short buffers and interrupted replies. It keeps a [listed name whose lookup failed](vfs-contracts.md#listing-with-attributes). |
| `backing_file`, `backing_file_unused` | The backend offers eligible bytes. The adapter checks access and identity, registers the loan and returns unused offers. |
| `InvalidationNotifier` | Inject a change sink into the library. The adapter implements it for the mounted session. |
| `check_move_in`, `link_child`, `remove_child_to_move` | Under exclusive coordination validate both parents, names, aliases and operation intent before dispatch. The target uses `add_child` for both rename and link. |
| `gone`, `moved` | Stage changes to origin paths, cache state and recovery records alongside the namespace operation. Verify final release and replay. |

A consumer check alone cannot undo a mutation inside the core. If the
public API cannot support a proof, retain the previous dispatcher for
the whole writable mount.

## Coordinating workspace changes

Use one writer-preferring read-write lock per workspace. Give normal
requests a shared guard. Require an exclusive guard for multi-step namespace
edits, settings changes, snapshot capture and checkout publication. Start
a request that might mutate the namespace in exclusive mode. Never upgrade
a shared guard from a callback. Queue new readers behind a pending writer.
Let the readers that were passed over go before the next writer, so that a
stream of namespace edits cannot starve a lookup.

Hydrate a cold directory in stages. Fetch its tree with no guard and no inode
lock. Then take both, check that the directory still has the same base, and
[publish the children](#publishing-a-child).

Take the workspace guard first. For mutations acquire one shared
`WriteGate` permit before entering the core. Never reacquire it in a
callback. Hold it through a backing offer and the
decision to accept or return it. The consumer entry point enforces this
for every transport. The read-only transition takes exclusive workspace
and gate access, drains in-flight changes and refuses new ones. Resolve
outstanding writable loans before claiming that a switch stopped writes.

The lock order is: workspace guard, `WriteGate` permit, inodes by ascending
ID, the state of one node, then overlay, the classifier's lock for deleting
bytes (`discarding`), classifier, overlay index, and last the rule cell of a
`.gitignore`. The code that both binaries share nests the last five in that
order: the classifier writes the index under its own lock, so that both say the
same. Never take one against it. The
[guard](../crates/jjfsd/src/core_backends/guard.rs) and the locks of node states
exist today. Debug builds [check their
order](../crates/jjfsd/src/core_backends/order.rs), and that no request holds
one while it waits for jj-daemon. Never reenter the core from an
observer or under a state lock. Drop all guards before waiting on
kernel notifications. Check cancellation in the adapter before publication.
Once publication starts, complete it even if the caller disconnects.
fuser 0.19 does not pass on the kernel's interrupts. Until it does, only the
end of the connection cancels by itself, and the request of a killed program
runs until its answer. A daemon that is to end can end what killed
programs wait for, but for changes, with `end_waits_of_killed_programs`.

### After a panic

The transport catches a panic in a request, logs it and answers `EIO`. The
worker goes on. If the panic came under an inode lock of core_vfs, that lock
stays poisoned: every request that needs this inode gets `EIO` and one more log
line, until a restart. For a directory that includes every lookup in it. All
other inodes go on. In the legacy binary a panic under the store lock fails the
whole mount in this way.

A change can lock several inodes, and a panic then poisons all of them. So
after a panic in a change the [workspace](../crates/jjfsd/src/core_backends/workspace.rs)
takes no further one: each gets `EROFS` until a restart. Reads, `fsync` and the
connection to jj-daemon go on. The restart finds every write that was answered.
A panic in a read ends no writes. The directory backend catches a panic in a
change of a name before it gets to the core. So the directory can still be read,
which for the root is the whole mount.

A [snapshot](../crates/jjfsd/src/core_backends/snapshot.rs) still works then, so
that the changes can be saved, but only if it can read everything that is here.
It fails on an entry whose state or inode lock is poisoned and names it. It never
skips one: a file that a snapshot leaves out looks deleted.

### A stalled object read

The [slow fetch contract](vfs-contracts.md#slow-fetches) says which requests
go on. One rule makes it possible: hold no core lock, state lock or workspace
guard during a call to jj-daemon. This covers `ReadTree` and `StatFile` as
well as content. The one exception is the last attempt of a
[checkout](#checkout-visibility). Legacy holds its store lock during the first
two, so one stalled call can stop the whole mount at any worker count.

* **Core gap:** `VfsCore::read` holds the inode mutex while the backend
  reads, and `OpContext` carries no cancel signal.
* **Consumer approach:** fetch before dispatch. Under the guard, note the
  object ID, origin path, range and generation. Release all locks and fetch.
  Take the locks again and check the handle, identity and generation. Then
  let the core read the staged bytes. Discard stale results. A callback that
  finds data missing returns to the consumer before any wait. Bound the
  number of retries.
* **Evidence:** the [Workspace](../crates/jjfsd/src/core_backends/workspace.rs)
  of jjfsd does this with the unchanged core. Its tests hold calls of
  `FakeCas`, without a mount.
* **What the core could offer:** a read that fetches outside the inode lock
  and can be cancelled.

#### Checkout of the file being read

Linux locks the page that a pending read fills. A checkout that replaces the
file must invalidate that page, so it waits for the read. This holds for any
implementation, and `jj edit` waits with it.

A fetch that gets no data fails after 10 s, or after two or three times that
when it first waited for its turn. A slow one that moves may take 2 min or
more, longer than jj-daemon waits for a checkout (120 s). Then `jj edit` reports
the outcome as unknown and jj-daemon drops the stream, while jjfsd has published
the new tree and still waits for the kernel. When jjfsd attaches again it names
the tree it serves, and jj-daemon settles the checkout from that.

The backends for core_vfs bound the wait. A checkout there cancels the fetches
of the content it replaces, and:

* **A read that waits goes on with the new content.** That can stall in the same
  way, so it does not end the wait by itself.
* **After 30 s the requests in the way end with `EIO`.** Then the kernel can
  drop the page, and jj-daemon gets the answer before it gives up. A write that
  waits for the content of the file ends in the same way, before any of it was
  accepted. jjfsd logs the path of each such file.
* **For reads the error stands for a second.** Until then a read of that file that
  needs jj-daemon fails with `EIO`, too. Otherwise the kernel's retry of the
  failed page would lock it again. A write or a checkout that comes later asks
  jj-daemon again.
* **Files with a waiting request come last**, so the kernel hears of every other
  change at once.
* **If the kernel is still not done**, jjfsd does not say that the checkout is
  finished, because the kernel may show old content. It logs an error and waits
  until jj-daemon drops the stream. Then it attaches again and names its tree, as
  above.

#### When all workers wait

Eight workers are the default on Linux. Eight stalled reads fill them, and
then no lookup starts. A limit on fetches alone does not help, because a read
that waits for its turn also occupies a worker.

The read-only candidate therefore waits without a worker: it hands the FUSE
reply to a bounded set of threads and returns the worker, so one worker would
be enough. It has four sets: 256 threads each for sizes and link targets, for
directories and for small files, and 128 for large ones. When every thread of a set waits, further requests of that kind wait
for a free one. Other requests go on.

#### Tests

Use [FakeCas](../crates/jjfsd/src/fake_cas.rs) to hold calls. Run each case
with one worker and with eight.

| Held call | Expected before it is released |
| --- | --- |
| One content read | With a free worker, a lookup, a listing, `fstat` of the same file and a checkout of another file finish |
| One content read, then a checkout of that file | The old bytes never show as the new file. For now the checkout finishes once the read ends. The [target](vfs-contracts.md#slow-fetches) is that it finishes without waiting for the fetch. Run it on a mount: a test that calls the dispatcher skips the kernel's page lock |
| As many content reads as there are workers | A lookup finishes, once replies no longer hold a worker. Before that, it finishes when one read ends |
| `ReadTree` or `StatFile` of one directory | Requests elsewhere finish |
| The tree read of a checkout, outside the guard | Requests finish and see the old tree |

### Checkout visibility

Serialize control requests per workspace. Prepare a checkout with no guard
held: fetch what it needs and record what the plan read. That is the served
root, the settings, and the base and generation of each entry it uses. Then
take the exclusive guard and check only that record. A directory loaded or a
file written elsewhere does not matter.

| Found under the guard | Result |
| --- | --- |
| The record still holds | Publish all changes in one transition |
| Something the plan read or changes is different | Release the guard and prepare again, at most twice. Then prepare while holding the guard, and publish |
| No `keep_entries_after_gen`, and a change that a snapshot would report | `DIRTY`. Nothing changes |
| A failed fetch or another real failure before publication | `INTERNAL`. The old view stays |

A busy workspace delays a checkout and does not fail it. Legacy behaves the
same way, because it holds the store lock from the first read to the last change.

The last attempt can fetch under the guard, and then the whole mount waits.
Keep the trees of earlier attempts, since an ID names fixed content. Only trees
that are new to the plan are left to fetch. A fetch fails after 10 s without
progress, so a frozen store fails the checkout and frees the guard.

**Open:** nothing bounds the total when the store is slow but answers, because
the number of fetches has no limit. jj-daemon waits 2 min for a checkout, then
drops the stream and reports the outcome as unknown. A shorter limit in jjfsd
would have to fail the checkout. Measure the held time on a slow link first.
Also open is the order in which a checkout changes the state directory, and what
a restart finds after each step.

Each request sees one side of that transition. Two requests can straddle it.

`CheckoutRequest` carries a target tree and no expected base. This check
detects local races during preparation. It cannot detect a stale sender.
jj-daemon checks `SnapshotResult.base_root_tree_id` before committing.
Preserve the protocol.

Collect changed parent/name pairs, inode attributes and data ranges while
publishing. Deliver them through the change sink after unlocking and before
acknowledging checkout. Include negative cache entries. Treat `can_cache` as
permission. Start a mount whose tree can change with zero entry and attribute
lifetimes, and disable data caching where coherence cannot be proved. Every
`stat` and path lookup then reaches jjfsd. Measure that cost on a mount. The
read-only candidate shows one tree for as long as it runs, so there the kernel
may keep names, attributes and data. Fail closed on a missed required
invalidation and reconcile before serving cached data again. What requests get
until then is open.

### A write during snapshot

1. Capture the served root and workspace `snapshot_gen` 7. Pin the file
   bytes at their last edit generation, which can be earlier than 7.
2. Upload the pinned bytes while the coordinator permits other work.
3. A writer stages generation 8 at the same path.
4. Return generation 7 in the snapshot result. Snapshotting clears nothing.
5. After committing, jj-daemon requests checkout with `keep_entries_after_gen`
   set to 7. Retire the changes up to generation 7. Keep generation 8 dirty
   and readable through the original handle.
6. Capture generation 8 on the next walk.

jj-daemon initiates snapshots. jjfsd signals `WorkspaceDirty`. Pin immutable
bytes under exclusive access and release coordination for the upload.

The protocol allows one request at a time. Hold an upload and start a second
command. Its request waits in jj-daemon until the snapshot is answered, so the
replies come in the order of the requests.

Test a daemon that breaks this rule separately. Today the
[control client](../crates/jjfsd/src/control.rs) queues the extra request. It
runs one at a time, in order of arrival, and answers each once with its own
request ID. A [test](../crates/jjfsd/tests/grpc_control.rs) covers this. Keep
that behavior.

Repeat with a rename between capture and acknowledgement. Resolve the
current name through the graph and retain the original object path for
clean reads. Check both parents. Linking to a tracked path must return
`EPERM`. Moving a linked name outside the ignored namespace must fail with
`EXDEV` before either parent changes.
For checkout, rebind an untouched cold directory to its new tree ID.
A later lookup must fetch the new tree without a full walk at checkout.

## Guarantees to prove before writable use

### Failure during a rename

A rename must be all or nothing. When it fails, every name, parent link and
byte stays as it was. After a crash, a restart shows the whole old state or
the whole new state of ignored names. The
[failed overwrite scenario](vfs-contracts.md#failed-overwrite-scenario) is the
acceptance test. Legacy is not the reference, because it loses names on a
crash. Expect a comparison with it to differ here.

* **Core gap:** `VfsCore::rename` removes the names, then adds them, and
  returns at the first error without an undo. Its timestamp updates can still
  fail after the move. No callback says that it belongs to a rename. A record
  written before dispatch stays behind when the core then refuses.
* **Consumer approach:** take exclusive workspace access, so no request sees
  a half-made edit. Make every check and reservation before dispatch, also
  those the core leaves to its caller, such as `ENOTEMPTY`. Tell the backends
  which edits to expect. Write one record inside the first callback that
  changes a name. An error there refuses the rename with nothing changed.
  Nothing after it may fail. If something does, stop the workspace and
  recover from the record. What requests get then, and the exit status, are
  open.
* **Cost:** the record is written with the exclusive guard and the inode locks
  held, so the whole mount waits for that write at every change of an ignored
  name. The inode store asks its callers to drop inode locks before blocking
  journal I/O. One appended line has no sync. An exchange is one append of up
  to three lines. Measure both on a slow disk.
* **What the core could offer:** a prepare step that knows both names and can
  fail, then a commit that cannot, with a rollback in between.

| Case | Evidence |
| --- | --- |
| Rename, exchange, create, link and unlink of ignored entries | Proven with a test-only prototype on the unchanged core and the existing index format. It fails every step, cuts the record at every byte and kills the process at every step. An exchange has no record type, so it replaces the index file. See the [tests](../crates/jjfsd/tests/core_namespace_contract.rs) |
| Tracked entries | Whole in memory. Not crash-safe: no record exists, so a restart shows the old names. This comes [after the migration](#sync-and-durability) |
| Renames of every kind of entry over every other | [Tests](../crates/jjfsd/tests/core_state_directory/rename.rs) on the real backends compare them with today's jjfsd. They fail the index append, and kill the process before it, after it and at the end |
| `mkdir`, `rmdir` and `symlink` | [Tests](../crates/jjfsd/tests/core_state_directory.rs) in the same way |
| Real mounts and power loss | Not proven. The index is not synced after each record |

Keep writes on legacy until each row that a mount offers is proven, except the
crash safety of tracked entries.

The prototype refuses with `EXDEV` what one index record can't describe:

* a rename or an exchange over an existing name, if one of the two is ignored
  and the other is tracked, in both directions;
* a move of a directory with entries of the other kind below it.

The candidate makes these renames, as today's jjfsd does. Every new or changed
file has a record there, so one index line describes them too. Both give `EXDEV`
only when a hard-linked ignored name, alone or in a directory, would move to a
name that is not ignored or to `.gitignore`. `mv` copies after `EXDEV`.

The candidate also gives `EXDEV` for an exchange of something as in the tree
with something new or changed. Only one of them has a record. So after a crash
the other one would be there twice, or not at all. The same goes for two
directories of the tree with something new or changed below either of them, an
ignored file or a link, too: after a crash the directories would be back, and
what was below one is in the other. An edit made after two clean directories
were exchanged still ends up there. Today's jjfsd makes these exchanges. Few
programs exchange names, and they have to handle `EXDEV`.

An exchange can put a directory at a name where the tree has a file. After a
crash the file of the tree is back there, and what was in the directory is in
`lost-*`, as with today's jjfsd.

The candidate gives `EXDEV`, too, if something that is not ignored would be
renamed to `.git` or `.jj`, or to a name below one. jj-daemon refuses a snapshot
that reports it. The copy that `mv` makes is ignored.

### Expected differences

The comparison of the two binaries has to show these differences, and no
others. A test shows each on both.

| What | Default jjfsd | Candidate |
| --- | --- | --- |
| A new or edited file, or a new symlink, that no snapshot has taken, after a crash | Its bytes or its target go to `lost-*` | Served again. A symlink in the place of a tracked name still goes to `lost-*` |
| An edited file that was renamed, after a crash | Its bytes go to `lost-*` | Served at the new name |
| A new file, directory or symlink called `.git` or `.jj`, and all below it | A change, and jj-daemon refuses every snapshot with it | Ignored. If the default jjfsd uses the state directory later, it is a change again |
| A file that was renamed to `.gitignore`, until the next snapshot | Its rules are not known, so no new file is ignored | Its rules count at once |
| A name of a hard link that is not ignored any more, after the snapshot that gives it a file of its own | Shows the time of that snapshot | Shows the times of the link: nobody wrote to it |
| The time of a directory that jj has and that holds a further name of an ignored file, a hard link, after a restart | Shows the time at which jjfsd put that name back | Shows the time at which its names last changed, so the restart alone does not make a build run again |
| Such a name that can't get a file of its own, for a full disk say | The snapshot leaves it out, and only the log says so | The snapshot fails and names the path |
| Such a name, while the kernel still takes it for the other file | The snapshot is answered, and a write to the name can still go to the other file | The snapshot waits up to 5 s for the kernel. Then it fails and names a path, and the next one waits again |
| A new file that only the user's excludes ignored, when jj-daemon comes back with others | Not announced. The next snapshot has it | Announced at once |
| Changes that a stop leaves behind, with exit status 3 | The next start moves the bytes to `lost-*` | The next start shows new and edited files again. A rename or deletion of a file that jj has may be undone |
| An exchange (`RENAME_EXCHANGE`) of something as in the tree with something new or changed | Done | `EXDEV`: see [above](#failure-during-a-rename) |
| A second signal while a stop waits for programs that use the unmounted files | No effect: the stop waits until they let go | The stop ends. What a program stored through a mapping, and the kernel has not written back by then, is lost |
| A new or edited file from before a restart, in a directory whose tree jj-daemon says it has lost | Is in `lost-*` since the start | Not in the snapshot, whose log says so. It stays on disk and is a change of the next commit that is checked out. A stop until then ends with status 3 |
| A snapshot that needs content from jj-daemon after the stop gave up | Fails | Is answered. Its checkout is refused on both, so the change is still left behind |
| A write at the largest offset that there is, or past it | Fails, but the file counts as changed | Fails with `EFBIG` at once, and the file is as before |
| A directory whose tree jj-daemon does not have or can't decode | Fails until the next start or checkout | Fails, and is asked for again after a second |
| What a program stored through a mapping, and the kernel has not written back, in a file that a checkout replaces | The page with it, from the old file, lies over the new content | The old file stays, with it, like any change |
| The same in a file that a checkout removes | It goes with the file | The file stays, with it |
| A checkout that replaces or removes a file that a program may have mapped, if a write to it is refused, or would be: its content can't be fetched, the disk is full | Goes on | Fails and names the file. The tree is the old one |

What a program stores through a mapping while a checkout runs can come after the
kernel has written the file back for it. It counts as made after the checkout
then. In a file that was replaced, the page with it, from the old file, lies over
the new content, as a change. A file that was removed is as after an `rm`: the
program still has it, and it is gone once the program closes it. If a write is
refused at that time, the program hears of it from `msync`, and the log names the
file.

The room for such a write is taken before the kernel writes back: a copy of the
file, and space at the end of the index. A file system that copies on every
write, such as btrfs or ZFS, needs new blocks even so. On a full disk it can
refuse the write. The checkout fails then, and what was stored is lost, with an
error for the program.

On both, a mount namespace that was made while the mount was there counts as a
program that uses the unmounted files until it ends. Users meet this with
sandboxed builds: jjfsd stays after a stop until every Nix build that began
while it was mounted has ended. `unshare -m` does the same, but not with
`--propagation slave`.

### Sync and durability

Separate process recovery, machine-crash durability and repository history.
Today a restart moves staged bytes of tracked files to a `lost-*` directory,
where the user [recovers them by hand](../crates/jjfsd/src/manifest.rs). The
target keeps the edit at its path. `lost-*` stays as the last resort for bytes
that no record explains. An older jjfsd on the same state still moves the edits
to `lost-*`.

The migration does not cover renames and deletions of tracked files. Their crash
safety comes after it. No record says that the old name is gone. So after a
crash such a file is back at its old name with the committed content. An edit
made before or after the rename is served at the new name, while the default
jjfsd moves it to `lost-*`. After a crash, the next start says in the log that
files are back and that a rename or deletion may be undone. If a deletion was
the only change, no record is left that could tell of it, so the start says
nothing. Covering the old name needs a new record. How to tell bytes
torn by a power loss from an edit is open for every file.

A successful sync must cover the required local records for that operation.
Only jj-daemon commits the resulting workspace changes.

The target sends the same observer event for file and directory sync.
It performs no backend flush. Hold the request kind and data-only flag
at the consumer boundary, validate the inode and flush the required bytes
and naming records outside the observer. Propagate storage and observer
errors before replying. Keep observers cheap and free of filesystem
reentry. A later release error cannot repair a successful sync reply.

Keep the [overlay index](../crates/jjfsd/src/overlay_index.rs) and
[recovery manifest](../crates/jjfsd/src/manifest.rs) as the references for
existing formats. Demonstrate both restart directions on copies of the
same state before relying on rollback.

### Evidence for switching dispatchers

| Boundary | Required evidence |
| --- | --- |
| Selection | Build both binaries and assert the live dispatcher. Run a non-jj mount and a non-FUSE consumer. |
| Read path | Compare listings, range reads, EOF, executable bits, links, marker discovery and failed-read retries against the same workspace. |
| Mutation | Inject failed create-and-open, stale append offsets, failed rename and sync errors. Check names, bytes and aliases after restart. |
| Workspace | Race snapshot and checkout with edits. Exercise cold subtrees, stale roots and outstanding kernel loans. A checkout succeeds under continuous lookups in unrelated directories, and under continuous writes to unrelated ignored files. |
| Transport | Require real mounts, backing acceptance and forced refusal. Count executed cases and reject skipped groups. |
| Rollback | Reopen both ways, compare recovered state and measure mounted performance with the same worker count. |

Keep matcher version negotiation, new marker protocols and chunking policy
separate from the dispatcher change. Preserve the existing wire format.
Run [conformance](../crates/jjfsd/tests/conformance.rs) with
`JJ_VFS_REQUIRE_DAEMON=1` and record the actual dispatcher in the fixture.
Extend [concurrent reads](../crates/jjfsd/tests/read_concurrent.rs),
[overlay restart](../crates/jjfsd/tests/write_overlay_restart.rs) and
[model tests](../crates/jjfsd/tests/write_model.rs). In isolated mounts
pause and kill the object peer mid-read and mid-write, throttle the link,
exhaust space and file descriptors and deny startup state access. Require
bounded failure, no false success and the recovery guarantees above on restart.
Run races with eight FUSE workers. Build test targets on macOS
before claiming support there.

Share production state logic and budget for two sets of backend bindings
and two test runs until retirement. Establish reads first, prove failures
and recovery next, then exercise complete workspace transitions.
Compare both binaries with the default of eight workers. Add a run with one
worker as a comparison setting. Require zero unexplained differences in data.
Test recovery against the guarantees above. Agree on mounted latency, throughput and memory
limits before a default change, and make it separately from worker tuning.

### The switch

Two changes end the migration, one right after the other:

1. **Switch:** `jjfsd` gets the core_vfs implementation. Its name, options,
   exit statuses and state directory stay. The candidate binary is deleted.
2. **Deletion:** core_vfs_reimpl and the backends written for it are deleted.
   Tests that guard behavior we keep are ported first.

The switch has two gates:

1. The Rollback row [above](#evidence-for-switching-dispatchers) passes: after a
   stop and after a crash with unsaved changes, the old and the new binary each
   reopen a copy of the state that the other wrote.
2. [Retiring an inode](#retiring-an-inode) is proven on a mount.

There is no waiting period between the two changes. To go back, deploy an older
commit or revert both. That is safe only because of the first gate. Benchmarks
compare the two implementations by commit.
