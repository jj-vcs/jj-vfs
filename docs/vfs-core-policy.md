# Using the public core_vfs API from jjfsd

## Summary

[core_vfs](../crates/core_vfs) is unchanged for clean reads: they pass through
its public API today. Other parts of the [jjfsd integration](vfs-integration.md)
have [known gaps](#when-the-public-api-is-not-enough), such as a fetch under
the inode lock and a rename that fails half-way. A writable mount needs
evidence for every operation it offers. Keep the legacy dispatcher available
as a separate build until that evidence exists. Select one dispatcher for the
lifetime of a mount.

| Question | Proposed decision | Cost |
| --- | --- | --- |
| Where should a missing guarantee be implemented? | First test a consumer implementation against the public API | The consumer must demonstrate ordering and recovery under failure |
| What if a consumer cannot enforce it? | Leave the operation out of the candidate. Record the gap, a reproducer and what the core could offer | Writable mounts stay on legacy while a required operation is missing |

This project does not edit core_vfs, and no plan depends on a change there.

## Evidence from a clean file

Run the [clean read tests](../crates/jjfsd/tests/core_read_contract.rs)
from the workspace root.

```sh
cargo test --locked -p jjfsd --test core_read_contract
```

The test exercises the target dispatcher with a test adapter, so it is
feasibility evidence. The read-only mount uses the
[backends of jjfsd](../crates/jjfsd/src/core_backends/mod.rs), which have tests of their own.

The fixture’s `CleanFile` implements the
target [FileBackend](../crates/core_vfs/src/core_vfs/backends/file_backend.rs)
around a production [JjFile](../crates/jjfsd/src/backends/jj_file.rs).
The target dispatcher resolves logical handles. The fixture supplies the
legacy context and a fake object store. The distinction matters at close.

1. Open a file twice. Each open gets a different logical handle.
2. Read the file through the first handle to populate its clean cache.
3. Inject a store failure and release the first handle.
4. The second handle can still read the cached bytes.
5. Release the second handle. Forward the last close to the legacy file.
6. Reopen the file. The next read reaches the failing store and returns `EIO`.

JjFile keeps one cache for all its handles, so it must survive until the last
one closes. The target calls `release` for each handle. The adapter counts the
open handles and forwards the last close.

The target dispatches each read once. A short read from JjFile can mark
the end of a cache window. The adapter keeps reading until the buffer is
full, JjFile returns zero or a fetch fails. The tests check that:

* a 20-byte read that starts ten bytes before the 4 MiB boundary returns all
  20 bytes and fetches only the second window;
* the same read fails when the second fetch fails. A 10-byte reply would tell
  the kernel that the file ends there;
* a read at or past the end of the file fetches nothing;
* after a failed fetch, an immediate retry on the same handle fails without a
  second fetch, and a retry after 1 s succeeds;
* the core accepts a handle of another inode. This is a limit of the core. The
  test shows why the adapter must check the pair.

Other cases compare byte ranges, executable modes and EOF, and reject a stale
handle. The fixture itself rejects writes and truncating opens, so that case
checks only that the dispatcher passes errors on.

### What these tests do not cover

The fixture has no overlay, so JjFile reads with `ReadFile` and never through
a descriptor from jj-daemon. [read_content.rs](../crates/jjfsd/tests/read_content.rs)
covers descriptors with the legacy dispatcher. The fixture translates errors
through errno, so it cannot certify portable error kinds. It ignores the
target `FsContext` and builds a legacy context of its own. So nothing here
shows caller identity, the clock or the operation origin crossing the boundary.
It also leaves out concurrent fetches, namespace visibility, kernel backing
loans and restart durability. Keep it out of the production dependency graph.

macOS is not covered either. The current code was only checked with
`cargo check` for macOS, on Linux. It was not built or run on a Mac.

A test that calls the dispatcher skips the kernel, so these cases are required
on a mount. The [read-only binary](../crates/jjfsd-core-vfs/tests/mount/main.rs)
covers the second one, and the [tests of the transport](../crates/core_vfs_fuse/tests/read_only.rs)
the last one for a mount that caches nothing. The others need tests before
rollout.

| Kernel behavior | Required result |
| --- | --- |
| It repeats a failed page read at once | One fetch while the failure is remembered (1 s), and a bounded wait |
| It reads ahead with sizes of its own, across the 4 MiB boundary | The right bytes and no short reply before the end |
| It keeps pages of an open file whose object changed | The checkout invalidates them, and the open handle reads the new bytes |
| It caches names and attributes | The adapter sets every lifetime. The core answers `can_cache: true` for each lookup and `getattr`, also for an absent name |

## When the public API is not enough

Start with the [contract inventory](vfs-contracts.md). Record the input,
expected observation, actual observation and smallest public API sequence
that reproduces the gap. Show why a consumer solution fails or requires a
second dispatcher. Include a passing control and a failing case. A missed
performance target needs matching workloads and contention measurements.

| Concern | Core today | Consumer approach | Evidence |
| --- | --- | --- | --- |
| Slow fetch | `read` holds the inode lock during the backend's read | [Fetch before dispatch](vfs-integration.md#a-stalled-object-read) | Done in the [Workspace](../crates/jjfsd/src/core_backends/workspace.rs) of jjfsd. Cancelling by checkout is open |
| Rename | A failure half-way loses names | [One record in the first mutating callback](vfs-integration.md#failure-during-a-rename) | Proven for ignored entries in a prototype. Crash safety of tracked entries comes [after the migration](vfs-integration.md#sync-and-durability) |
| Create and open | Two calls, so a lookup can see the file in between | Hold exclusive workspace access over both. Undo the create if the open fails | The prototype hides the file until it is open, and undoes the create if the open fails |
| Sync | Sends an event and flushes nothing | Flush and report the error before the reply | Proven in a [prototype](../crates/jjfsd/tests/core_file_contract.rs), without power loss |
| Handle ownership | Finds a handle by its number, for any inode | Check the pair before dispatch, in one place for every transport | The read contract test shows the gap. The [Workspace](../crates/jjfsd/src/core_backends/workspace.rs) of jjfsd checks the pair |
| Refused backing loan | Does not tell the backend | The adapter learns of the refusal and tells the library, which reaches the backend through the inode store | To be proven. Until then every offered loan stays pinned |
| Retirement | Removing an inode is documented as safe only before the kernel saw it | [Remove it when nothing refers to it](vfs-integration.md#retiring-an-inode) | Proven for files in a [prototype](../crates/jjfsd/tests/core_file_contract.rs). Directories and a mount are open |

An approach fails when it needs private core state, or when another request
can see a state that it should hide. Then leave the operation out.

Invalidate kernel caches only after all inode locks are released, as the
[inode store](../crates/core_vfs/src/core_vfs/inode_store.rs) requires. An
[observer](../crates/core_vfs/src/core_vfs/op_context.rs) that filters by
origin runs under those locks. It may only record what to invalidate. The
change sink delivers it after the operation returns.

The jjfsd owner maintains each reproducer and the fallback. A description of
what the core could offer names the callers, lock order, return values, time
of failure and the effect on existing backends. It asks for the narrowest
general change. Last close is an example: `VfsCore::release` already updates
`open_count` before it [calls the backend](../crates/core_vfs/src/core_vfs/vfs_core.rs),
so it could pass on whether this was the last handle. Until the core offers
that, jjfsd keeps its own counter. Avoid a private core fork or dispatching
individual requests to a second graph.

The [Workspace](../crates/jjfsd/src/core_backends/workspace.rs) is the single
entry point for every transport. It checks the handle pairs, fetches with no
lock held and drops a result whose content was replaced meanwhile. A transport
that calls `VfsCore` directly gets none of this.

## A case the existing API covers

A directory lists a file but the store cannot supply its bytes. The
[fetch contract](vfs-contracts.md#fetch-policy)
requires the caller to distinguish a missing object from an absent name.
Classify the failure at the object boundary. Preserve `DeadlineExceeded`
for a timeout and use [VfsError::with_errno](../crates/core_vfs/src/core_vfs/error.rs)
to return `EIO` on Linux. Keep `NotFound` for a proven absent name.
Test the kind before transport conversion and the application result after
conversion. The generic errno defaults of the core stay as they are, since
other callers use them.
