# Ignored Files Overlay

## Summary

jjfsd serves every file a build writes inside a mount. Stock jj skips ignored files at snapshot time, but jjfsd records every write as a dirty entry and has no ignore filtering anywhere, so a build that writes into `target/` would flood each snapshot and upload. The design below keeps ignored files in a local overlay that never reaches a snapshot or an upload.

Two gaps stand out. First, until the write-ahead log lands, a restart of jjfsd can lose writes that jjfsd acknowledged before a crash, and the acceptance case for this stays in the suite and fails until the log lands. The log is a stretch goal for this demo. Second, passthrough I/O needs `CAP_SYS_ADMIN`, so the 1.2 gate on the standard I/O path is the gate most mounts will face.

Labels: AGREED marks a decision the owners took. PROPOSED marks a design choice that still needs a reviewer's pick. OPEN marks a question with no choice yet. [V] marks a claim verified in source, with the path.

Agreed:

* **Architecture:** jjfsd evaluates ignore rules itself, with jj's own matching code linked as a library. No RPC runs on the create path.
* **Classification:** an entry is classified at create time, before it enters the dirty set. Overlay entries never enter the dirty set, never send `WorkspaceDirty`, and write no log record.
* **Ignore rule source:** classification follows stock jj exactly. Tracked status comes from the working-copy commit's tree, and a tracked path stays tracked whatever the rules say. Ignored status comes from the `.gitignore` files on disk, applied per directory from the root down, then the excludes. The rules are not taken from the commit.
* **Checkout collision:** when a checkout tracks a path that holds an ignored overlay copy, the committed version shows at the path. The local copy stays in the overlay, hidden.
* **Promotion:** a file that stops being ignored and is not tracked becomes an ordinary untracked file. Stock jj's auto-track and size rules decide whether it is snapshotted.
* **Ignore sources:** the same files stock jj reads with a git backend.
* **Renames across the boundary:** follow stock jj. There is no `EXDEV` error.
* **Disk full:** no overlay quota. A full disk returns `ENOSPC` to the process.
* **Performance gates:** at most 1.2 times the stock baseline on the standard I/O path, and at most 1.05 times with passthrough, for a full cold compilation.
* **Passthrough privilege:** opening a backing file needs `CAP_SYS_ADMIN` in every kernel release checked.
* **Meaning of "lose a write":** a process crash only. Power loss and kernel crash are out of scope.
* **Write-ahead log:** a stretch goal. Until it lands, a jjfsd restart can lose writes acknowledged before a crash.
* **Untrack:** `jj file untrack` on an ignored tracked path keeps the file on disk as an overlay entry.
* **Excludes:** checked before every snapshot, not only at attach.
* **Attach and startup:** settings are the reply to the attach request, and jjfsd serves no mount until they arrive.
* **Messages:** the settings message and the untracked-paths message from jj-daemon to jjfsd.
* **Overlay command:** the name `jj vfs overlay list` and `jj vfs overlay delete`.
* **jj-lib pin:** 0.48.0 as a caret requirement.

Proposed:

* **Settings reply shape** and the **stat mechanism** for excludes.
* **Excludes in jj-daemon:** jj-daemon resolves the global and repository excludes and sends the bytes.
* **Auto-track and size in jj-daemon.**
* **Restart:** jjfsd rebuilds overlay state at attach by scanning the overlay mirror.
* **Passthrough fallback:** mounts without the capability use the standard path.
* **Untrack keep flag** on the checkout request.
* **Overlay command requests** between the CLI, jj-daemon and jjfsd.
* **Size limit in the settings,** so files over it skip the upload.

Open, each with a recommended default in [Open items](#open-items):

* **Kernel cache settings** for the mount.
* **`mmap` on ignored files.**
* **Settings timeout** of 3 seconds.
* **Overlay command served by jjfsd directly** instead of through jj-daemon.
* **Untracked files in staging on restart:** covered by the write-ahead log stretch goal.

## Current behavior on main

### Stock jj

Stock jj is the reference behavior. jj-daemon is built from the team's fork of jj, which is on GitHub and will move. The fork builds on jj-lib 0.48.0 [V] (`Cargo.toml` of the fork, line 24).

* **Matcher:** `GitIgnoreFile` in `working-copy/src/gitignore.rs` of the fork has the public functions `empty`, `chain`, `chain_with_file`, `matches_file` and `matches_dir`. It wraps `gix_ignore::Search`, which cannot be serialized, so a compiled matcher cannot cross a process boundary. [V] jj-lib 0.43.0 exports the same type with the same functions as `jj_lib::gitignore::GitIgnoreFile`. [V] (`src/gitignore.rs` in the jj-lib 0.43.0 crate source). The matcher is existing code in both versions.
* **Chaining:** the snapshot walk in `local-working-copy/src/local_working_copy.rs` reads the `.gitignore` of each visited directory and chains it onto the parent's matcher. The reading function is private to that crate. [V]
* **Ignored directory:** if `matches_dir` is true and the path is not force-tracked, the walk visits only already-tracked paths below it through `visit_tracked_files`. A `.gitignore` inside an ignored directory has no effect. [V] (`local_working_copy.rs` lines 1817-1827 and 1898)
* **New ignored file:** a file with no current state that matches an ignore rule and is not force-tracked is skipped. [V] (line 1847)
* **Tracked file:** a file with a current state stays tracked even if a rule matches it, because the ignore test applies only when no state exists. [V]
* **Auto-track and size:** a new file that fails the auto-track fileset stays untracked with reason `FileNotAutoTracked`. A new file larger than `snapshot.max-new-file-size` stays untracked with reason `FileTooLarge`. [V] (`local_working_copy.rs` lines 1857 and 1870) The default of "1MiB" is set in `cli/src/config/misc.toml` line 59. [V]
* **Base ignores:** `base_ignores` in `cli/src/cli_util.rs` (lines 1123-1163) chains the file named by `core.excludesFile`, falling back to `$XDG_CONFIG_HOME/git/ignore` or `$HOME/.config/git/ignore` (lines 1127-1147), and chains `.git/info/exclude` (line 1157), when the backend is git. Stock jj has no switch for global excludes: with a git backend it always chains both. [V] The function returns a compiled matcher, not file bytes.
* **Checkout over an existing file:** `can_create_new_file` in `local_working_copy.rs` opens the path with `create_new`. If the path exists, the update is skipped and the file stays. The CLI then reports that some updates were skipped because of conflicting changes (`cli/src/cli_util.rs`). [V]
* **`jj file untrack`:** `cli/src/commands/file/untrack.rs` does not check up front that paths are ignored. It removes the paths from the tree (lines 62-67), calls `reset` (line 77), takes a snapshot (line 80), and fails with "'x' is not ignored" (line 97) when a path comes back. On success it prints nothing and the file stays on disk. [V]
* **Snapshot before checkout:** stock jj snapshots the working copy before it checks out another commit, so a tracked file with unsaved edits is saved first. [V]

### jjfsd

jjfsd lives in this repository. The dirty-state code is on `main`.

* **Dirty state:** [crates/jjfsd/src/overlay.rs](../crates/jjfsd/src/overlay.rs) keeps a per-workspace `gen` counter. Every mutation takes the next value. Entry changes are recorded in the nodes that own them. Written bytes live in staging files under `<state dir>/staging`. [V]
* **Crash handling:** `Overlay::new` calls `move_leftovers_aside` (line 213), which moves `staging` and `pins` of a previous run to `<state dir>/lost-<unix seconds>/` on every start, and takes an exclusive lock on `<state dir>/lock`. A crash before a snapshot loses staged bytes from the workspace. No write-ahead log exists. [V]
* **Snapshot and checkout:** [crates/jjfsd/src/snapshot.rs](../crates/jjfsd/src/snapshot.rs) walks the dirty entries. [crates/jjfsd/src/checkout.rs](../crates/jjfsd/src/checkout.rs) swaps the root to a new tree and drops dirty entries with `gen` at most `keep_entries_after_gen`. [V]
* **Protocol:** [jjfsd.proto](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto) defines `WorkspaceDirty`, `SnapshotRequest`, `SnapshotResult`, `CheckoutRequest` and `keep_entries_after_gen`. It states that a snapshot carries every changed path with no ignore filtering. `ControlAttach` (line 366) is the first message on the `Control` stream (the rpc at line 122) and goes from jjfsd to jj-daemon. `ControlFromDaemon` (line 356) holds only `SnapshotRequest` and `CheckoutRequest`, so jj-daemon sends nothing back at attach. [V]
* **Reconnect rule:** the comment on the `Control` rpc says jjfsd keeps serving its mount while jj-daemon is away and retries. When the stream ends with `FAILED_PRECONDITION`, jjfsd unmounts unless it holds writes not yet snapshotted. Then it keeps the mount and tries to attach again every 30 seconds. [V]
* **Startup order:** `main.rs` connects, lists workspaces, mounts, and only then runs the `Control` stream (comment "Startup order" at the top of the file). The mount is served before any attach. [V]
* **Ignore handling:** none. A search of `overlay.rs` for ignore handling finds nothing, and the protocol comment above says so. [V]
* **Library version:** the workspace manifest of this repository pins jj-lib 0.43.0 ([Cargo.toml](../Cargo.toml) line 19), while the shared jj-lib version of the repositories is 0.48.0. [V]

### jj-daemon

jj-daemon lives in the fork named above. Its `daemon/src/vfs/working_copy.rs` has no handling of ignore rules: no matcher, no `.gitignore` read. [V] It commits every entry that a snapshot returns. A search for the word "ignore" in that file finds one hit, in a comment about conflicts, which does not concern ignore rules. [V] Its `reset` (line 495) stores the new tree and commit id and sends nothing to jjfsd. [V]

## Requirements

* **a. Tracked files stay tracked:** a file that is in the commit and matches an ignore rule stays tracked. Edits to it are snapshotted. This matches stock jj.
* **b. Ignored entries survive a checkout:** moving the workspace to another commit keeps ignored files and directories in place, including a build directory. When the new tree tracks a path that holds an ignored copy, the committed version shows and the copy is kept hidden.
* **c. Ignored entries stay out of snapshots and uploads:** a snapshot lists no ignored entry, jjfsd uploads none of their bytes, and `WorkspaceDirty` does not fire for them.
* **d. Placement, lifetime, cleanup, disk full:** ignored bytes have a defined location, a defined lifetime, a way to list and delete them, and a defined failure when space runs out.
* **e. Performance:** a cold compilation inside the mount takes at most 1.2 times the stock baseline on the standard I/O path, and at most 1.05 times with passthrough.

## Options for who evaluates ignore rules

| Option | Evaluator | Create-path cost | Fidelity to jj | Verdict |
| --- | --- | --- | --- | --- |
| A | jj-daemon, per directory, over RPC | One round trip per new name in a non-ignored directory, or per directory with a cache | Exact | Rejected |
| B | jjfsd, with a hand-written `.gitignore` parser | None | Drifts from jj semantics | Rejected |
| C | jjfsd, with jj's matching code as a library | None | Exact, same code | Chosen |

**Option A.** jj-daemon would answer "is this path ignored" for a directory. jjfsd holds the uncommitted bytes of `.gitignore` files, so jj-daemon would have to ask jjfsd for them while jjfsd waits for the answer on the create path. That call is circular. A per-name cache also needs a round trip for each new name in a non-ignored directory, which is the usual case in a source tree.

**Option B.** A hand-written parser in jjfsd matches no external reference. Git and jj differ on negation, anchoring, directory-only patterns and nested files, and every fix in jj would need a copy. The result drifts from jj's semantics.

**Option C.** jjfsd links jj-lib and runs the same matcher as `jj status`. The cost is that jj's matching code now sits in jjfsd, which contradicts the aim of keeping jj knowledge out of jjfsd. The exception is recorded here and limited to ignore matching. Evaluating the auto-track fileset in jjfsd would go beyond that exception, so the fileset stays in jj-daemon. AGREED: option C.

## Design

### Architecture

<!--
Diagram styling: Mermaid flowchart LR with Light/Dark-adaptive jj palette and basis arrows. Edit below and preview in Markdown.
-->
```mermaid
%%{init: {"themeVariables": {"fontSize": "13px"}, "flowchart": {"curve": "basis", "nodeSpacing": 20, "rankSpacing": 34, "padding": 10}}}%%
flowchart LR
    classDef client fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef daemon fill:#4051B5,stroke:#6C7EE1,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef state fill:#E07A3824,stroke:#D9732B,stroke-width:1.5px,rx:10,ry:10;
    classDef cache fill:#8E6CC424,stroke:#8E6CC4,stroke-width:1.5px,rx:10,ry:10;
    classDef store fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px;

    App("Build tool<br/>create or write"):::client
    Fuse("FUSE<br/>request"):::client
    Daemon("jjfsd<br/>classify at create"):::daemon
    Rules("Ignore matcher<br/>per-directory cache"):::cache
    Dirty("Dirty set<br/>and WorkspaceDirty"):::state
    Ovl[("Overlay<br/>ignored bytes")]:::store
    Jd("jj-daemon<br/>settings and snapshots"):::client

    App --> Fuse --> Daemon
    Daemon --> Rules
    Daemon -->|"not ignored"| Dirty
    Daemon -->|"ignored"| Ovl
    Jd -->|"Settings"| Daemon
    Dirty -->|"snapshot"| Jd

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```

AGREED: jjfsd owns three structures for ignored paths:

* **Matcher cache:** one compiled matcher per directory, chained from the parent as the stock snapshot walk does. The cache lives in memory and is rebuilt on demand.
* **Overlay store:** a directory tree of files and metadata under the state directory, holding the bytes of ignored entries and the record of which are hidden.
* **Classification result:** a flag on each entry in the inode store telling which side it belongs to, so later calls skip the matcher.

AGREED: jj-daemon owns the settings and the commit. It never sees overlay entries. The protocol changes in three places: the settings message, the untracked list and the keep flag on the checkout request, all described below.

### Classification

AGREED: tracked and ignored are separate questions, and the answers come from different places. Tracked status comes from the working-copy commit's tree. Ignored status comes from the rule files. A tracked path stays tracked whatever the rules say. The four combinations:

| | Ignored | Not ignored |
| --- | --- | --- |
| Tracked | A committed file that a later rule matches stays tracked, and its edits are snapshotted | An ordinary source file in the commit |
| Untracked | Build output such as `target/app.o` goes to the overlay | A new source file is untracked, and stock auto-track and size rules decide whether a snapshot adds it |

### Ignore sources

AGREED: ignore classification follows stock jj exactly, and the rules are not taken from the commit. The option of reading them from the working-copy commit was considered and not adopted. jjfsd applies the `.gitignore` files on disk per directory from the root down, then the excludes, which is what stock jj does on each snapshot. jjfsd classifies a new path at create time with the same rules and order, and reloads a `.gitignore` as soon as it sees the write.

AGREED: jjfsd reads the same files as stock jj with a git backend:

* **Repository files:** every `.gitignore` in the mount, including every `.gitignore` jjfsd itself writes.
* **Global excludes:** the file named by `core.excludesFile`, or `$XDG_CONFIG_HOME/git/ignore`, or `$HOME/.config/git/ignore`.
* **Repository excludes:** `.git/info/exclude` of the backing git repository.

PROPOSED: jjfsd does not read the global and repository excludes itself, because that needs the backing repository and the user's git configuration. jj-daemon resolves the same paths with the logic of `base_ignores` (`cli/src/cli_util.rs` lines 1127-1157, including both fallbacks) and sends the file bytes in the settings message. Because `base_ignores` returns a compiled matcher, jj-daemon needs a small helper that returns the paths and bytes. A user who ignores `.idea/` in a global file gets the same result in a mount as in a stock checkout.

AGREED: the excludes are checked before every snapshot, not only at attach. A change to either file takes effect at the next snapshot, as it does for stock jj at each command.

PROPOSED: the mechanism is a stat. Before each snapshot request, jj-daemon stats the global excludes file and `.git/info/exclude`, and sends the settings message again when either changed. A snapshot request never goes out with stale excludes.

### Settings at attach

AGREED: a settings message flows from jj-daemon to jjfsd. It is the first message jj-daemon sends on the `Control` stream, as the reply to the attach request (`ControlAttach` at line 366 of [jjfsd.proto](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto), the `Control` rpc at line 122). It is not a separate exchange, so it adds no round trip beyond the attach itself. `ControlFromDaemon` has no such message today, so the protocol change is an addition.

PROPOSED: the shape of the reply. It is a new `Settings` message in `ControlFromDaemon`, and it carries:

* **Ignore bytes:** the global and repository excludes described above. The bytes of a `.gitignore` file in the tree are not part of it.
* **jj-lib version:** the version that jj-daemon is built with. jjfsd compares it with its own and fails attach with an error that names both versions when they differ, because both sides link the same matcher.

PROPOSED: auto-track and the size limit stay in jj-daemon and are not sent (see [Untracked class](#untracked-class)), unless the size limit item under [Open items](#open-items) is accepted.

Serving order:

* **Startup, AGREED:** jjfsd does not serve a mount until the settings arrive. If jj-daemon cannot be reached at startup, jjfsd exits with an error and serves no mount. Today `main.rs` mounts before it opens the `Control` stream, so mounting after attach is a plan step.
* **Mid-session, AGREED:** if jj-daemon is lost during a session, the existing rule applies. jjfsd keeps the mount while it holds unsaved writes and retries attach every 30 seconds. A new stream starts with a new attach, and the settings reply to it replaces the old settings.
* **Timeout, OPEN:** if the settings do not arrive within a set time after attach, attach fails with an error that names the missing message and the timeout. The value of 3 seconds is a starting point.

### Classification at create time

AGREED: when FUSE creates a file, directory, symlink or hard link, or renames an entry into a new directory, jjfsd evaluates the matcher for the new path before it records anything.

1. Find the matcher for the parent directory from the cache. Build it by chaining from the nearest cached ancestor if it is missing.
2. If the path matches an ignore rule, mark the entry as overlay, store its bytes in the overlay store, and return. The entry does not enter the dirty set, does not take a `gen` value, does not send `WorkspaceDirty` and writes no log record.
3. Otherwise record the entry as dirty, as today.

The matcher runs on every create in a non-ignored directory. The cache avoids only the rebuild of the matcher chain, not the call. Directories follow stock rules: a directory that matches and has no tracked entries below it is an overlay directory, and everything created below it is an overlay entry without a matcher call, since stock jj also ignores a `.gitignore` inside an ignored directory. A matching directory with tracked entries below it is covered in [Ignored directory with tracked files](#ignored-directory-with-tracked-files).

### Invalidation rules

PROPOSED: the table lists what each event invalidates.

| Event | Invalidates |
| --- | --- |
| `.gitignore` created, edited, deleted or renamed through the mount | That directory's subtree |
| Checkout whose tree changes a `.gitignore` entry | The directories whose `.gitignore` entry differs between the old and new tree |
| Settings message with different ignore bytes | Everything, from the root |

Invalidation drops the cached matchers for the prefix and marks it for reclassification. At the next snapshot, jjfsd evaluates the entries below a marked prefix against the new matcher:

* An overlay entry that no longer matches is promoted (see [Promotion](#promotion)).
* A dirty entry that now matches an ignore rule and was never tracked is moved into the overlay. An entry that the base tree tracks stays tracked and dirty, as stock jj does.

Snapshot-time reclassification applies only to marked prefixes. A snapshot with no marked prefix does no ignore work. A promotion that happens during a snapshot walk takes a `gen` above the `snapshot_gen` of that walk, so the walk does not include it and a second snapshot follows.

### Untracked class

AGREED: jj-daemon tells jjfsd after each snapshot which paths stay untracked and why. PROPOSED: jj-daemon applies the auto-track fileset and the size limit when it snapshots, as stock jj does. Without a home for the results, a promoted file that fails them would be dropped by a checkout's retire step, which removes dirty entries with `gen` at most `keep_entries_after_gen`. The protocol change:

* **Message:** `SnapshotResult` flows from jjfsd to jj-daemon, so it cannot carry the list back. A new message from jj-daemon to jjfsd, sent after each snapshot, lists the untracked paths with their reason (`FileNotAutoTracked` or `FileTooLarge`). The reason values match the stock ones.
* **Class:** jjfsd keeps those entries as their own class. The bytes stay in staging, the entries do not count as dirty, and a checkout's retire step never drops them.
* **Status:** `jj status` shows them as untracked, with the stock reason.
* **Re-evaluation:** a settings or excludes change re-evaluates them, so a raised size limit lets the file through at the next snapshot.

### Data placement

* **Location, PROPOSED:** the overlay lives on the same filesystem as the staging area, in `<state dir>/overlay`. It has no quota of its own. The disk is shared with the jj store and with snapshot staging (see [Disk full](#disk-full)).
* **Layout, PROPOSED:** a mirror of the mount's path tree, one file per ignored file, plus a metadata file per directory holding modes and timestamps.
* **Promotion cost, PROPOSED:** moving a file from the overlay to staging is one `rename`, because both sit on one filesystem. A rename within one filesystem is atomic, so a file is in the overlay or in staging, never in both and never in neither.
* **Read and write path, PROPOSED:** overlay reads and writes go through the normal FUSE handlers to the backing files, which is the standard path used when passthrough is not available.

AGREED: opening a backing file for FUSE passthrough needs `CAP_SYS_ADMIN`. The source of every kernel release from 6.15 through the 7.4 pre-release requires it (checked in source; 6.16, 6.18 and 7.1 not fetched). Newer kernels do not remove the requirement. Passthrough needs kernel 6.9 or later. Granting `CAP_SYS_ADMIN` to jjfsd is a security decision the owners have not taken.

PROPOSED: passthrough is an optional speed-up for mounts that hold the capability. A mount without it uses the standard path, which is what an unprivileged mount gets. The acceptance run records which path it measured. Passthrough has one limit: it covers reads and writes of files open through it. Lookup, getattr, readdir and create still reach jjfsd, so a stat-heavy build pays for them unless the kernel's attribute and entry caching absorbs them.

### Lifetime and restart

* **Lifetime, AGREED:** the overlay directory survives unmount and jjfsd restart, and is deleted when the workspace is removed.
* **Staging on restart, AGREED:** `Overlay::new` still moves `staging` and `pins` into `lost-<seconds>` as on main. The overlay directory is excluded from that step on purpose, because it holds long-lived build outputs. The move of staging is also the reason the write-ahead log is needed: bytes that a process acknowledged but did not snapshot are in staging, and the move puts them out of the mount's reach after a crash.
* **Rebuild, PROPOSED:** at attach, jjfsd rebuilds the overlay state by scanning the overlay mirror. It classifies each entry against the base tree and the current settings: an entry whose path the base tree tracks is hidden, an entry that no longer matches an ignore rule is promoted, and the rest stay ignored.
* **Leftovers, PROPOSED:** a crash leaves the overlay in place. Files in `lost-<seconds>` directories and entries the scan cannot classify are listed as leftovers by `jj vfs overlay list`.

### Write-ahead log

AGREED: "lose a write" means a process crash only, that is, jjfsd or jj-daemon killed. Power loss and kernel crash are out of scope, so no `fsync` is required before a reply.

AGREED: the write-ahead log is a stretch goal for this demo. Until it lands, a restart of jjfsd can lose writes that were acknowledged before a crash, because the restart moves staging aside. The acceptance case for this stays in the suite and fails until the log lands. The log is planned and its design is not part of this document.

### Disk full

AGREED: there is no overlay quota and no overlay byte count. A write to a full disk returns `ENOSPC` to the process. jjfsd never evicts an overlay file on its own, because an automatic eviction would delete a build output or a hidden local copy without the user's knowledge. The error log line names the overlay path, so the user can see where the space went.

Risk: the disk is shared with the jj store and snapshot staging, so a full disk can also stop snapshots and store writes. Nothing in this design reserves space for them.

### The overlay command

AGREED: the command is `jj vfs overlay list` and `jj vfs overlay delete`, a subcommand of the jj CLI in the fork, not of jjfsd.

PROPOSED: the requests. The path is jj CLI to jj-daemon (a new request), then jj-daemon to jjfsd over the `Control` stream (a new request and reply that lists overlay entries with sizes, or deletes them). The subcommands are:

* **`jj vfs overlay list`:** prints hidden copies and leftovers with their paths and sizes, and the total.
* **`jj vfs overlay delete <path>...`:** deletes the named entries. A hidden copy is deleted from the overlay and does not return. A leftover is deleted after a check that no open handle refers to it.

`jj vfs overlay list` is the place where a user finds the copies that a checkout hid. Whether jjfsd should serve these requests directly, without the relay through jj-daemon, is OPEN (see [Open items](#open-items)).

## Behavior in edge cases

### Checkout collision

AGREED: a build writes `gen/config.rs`, which a rule ignores. A teammate's commit later adds a tracked `gen/config.rs` with different content.

```text
1. Tree T1 ignores gen/. The build creates gen/config.rs (local bytes L). It goes to the overlay.
2. jj-daemon sends CheckoutRequest(T2). T2 tracks gen/config.rs (committed bytes C).
3. jjfsd swaps the root to T2. The path gen/config.rs resolves to C.
4. The overlay still holds L, marked hidden. A read of gen/config.rs returns C.
5. A snapshot lists no change at gen/config.rs: C matches the base tree, L is not uploaded.
6. `jj vfs overlay list` shows gen/config.rs (hidden, size of L).
7. A later checkout to a tree that does not track gen/config.rs shows L again.
```

Stock jj keeps the existing file and skips the update. The overlay shows the committed version instead, because the mount can hold both and a read must not return bytes that the commit does not contain. Writing to the path while hidden writes to the committed version, which becomes a dirty entry like any edit of a tracked file.

A hidden copy differs from a file that was tracked. When a normal checkout moves to a tree without a tracked path, jjfsd deletes the file, as stock does. Stock jj snapshots before the checkout, so a tracked file with unsaved edits is saved first. Only `jj file untrack` keeps a file (see [jj file untrack](#jj-file-untrack)).

### Ignored directory with tracked files

AGREED: stock jj visits the tracked paths inside an ignored directory (`local_working_copy.rs` line 1826, `visit_tracked_files`). A matching directory is therefore an overlay directory only when the base tree has no entry below it.

* **Rule:** tracked entries under an ignored directory stay tracked, and only untracked entries go to the overlay.
* **Edits:** an edit of a tracked file below the directory is a dirty entry and is snapshotted.
* **New names:** a new file below the directory is classified as an overlay entry, whatever its name. Stock jj skips it for the same reason: the directory is ignored and the file has no state.
* **Listing:** a readdir of the directory merges the tracked entries and the overlay entries, as in the next case.

### Promotion

AGREED: an overlay file becomes non-ignored when a `.gitignore` edit removes its rule, or when a checkout changes the rules. When the new commit does not track the path, the file becomes an ordinary untracked file.

* The file moves from the overlay to staging with one `rename` and enters the dirty set.
* Stock rules then decide, in jj-daemon. A file that passes the auto-track fileset and the size limit is snapshotted and uploaded. A file that fails either stays untracked, joins the untracked class, and shows in `jj status` with the stock reason.
* There is no separate threshold and no deferred state. If the user raises the size limit later, a settings invalidation re-evaluates the file.

### Directory renames

AGREED: a rename that moves a directory across the overlay boundary follows stock jj, where a move is a delete of the old paths plus creation of new files.

* The old paths are removed from the side they were on.
* The new paths are new files. Each is classified at the new location, and auto-track and size rules apply to those that land on the non-ignored side.
* jjfsd walks the moved subtree to classify each entry. The cost grows with the subtree size, and the performance gates do not cover this path.
* No `EXDEV` error is returned to the caller, even though the two sides may differ in storage. The rename is performed by jjfsd as a move between them, with each file moved by `rename` on the shared filesystem.

### Directories with ignored and tracked parts

AGREED: a directory can hold both ignored and non-ignored entries, such as `src/` with a rule for `*.o`.

* The directory itself is non-ignored and tracked or dirty as usual.
* Each child is classified by its own name against the directory's matcher.
* A readdir merges both sides into one listing. A name that exists on both sides shows the non-overlay entry, and the overlay copy is hidden.
* A directory is removed only when both sides are empty. Removing the non-ignored side does not delete the overlay side.

### Rename or move between classes

AGREED: the three cases follow stock jj.

* **Ignored to non-ignored, untracked in the base:** promotion, as above.
* **Non-ignored dirty file to an ignored name:** the dirty entry is deleted, with a `Deleted` record if the base tracks the old path, and the bytes move to the overlay at the new path.
* **Tracked file renamed to an ignored name:** the old path is recorded as deleted in the snapshot. The new path is an overlay file and is not committed. This matches stock jj, which does not track a new ignored file.

### jj status

AGREED: `jj status` runs a snapshot, so it shows the same lists as before for non-ignored entries. Overlay entries do not show. A promoted file that fails auto-track or the size limit shows as untracked with the stock reason. Hidden copies do not show in `jj status`, because they are not part of the workspace. `jj vfs overlay list` shows them.

### jj file untrack

AGREED: `jj file untrack` on an ignored tracked path removes the path from the tree, keeps the file on disk as an overlay entry, and prints nothing on success. This is stock behavior, verified in `cli/src/commands/file/untrack.rs` lines 62-97. [V] Stock fails with "'x' is not ignored" if a path comes back as not ignored. Here the path matches an ignore rule, so there is no failure. A path that does not match an ignore rule stays a dirty entry, and the snapshot adds it back, which gives stock jj's error.

AGREED: the keep is specific to untrack. A normal checkout to a tree without the path deletes the file, as stock does, and stock jj snapshots before a checkout, so a tracked file with unsaved edits is saved first.

PROPOSED: the protocol shape. The reset in jj-daemon (`daemon/src/vfs/working_copy.rs` line 495) reaches jjfsd as a checkout request to the new tree. After an untrack, that request carries a flag meaning keep files that are now untracked and ignored. jjfsd then moves those files into the overlay instead of deleting them. Checkout requests without the flag delete such files.

## Performance and acceptance

### Gates

* **Standard path gate, AGREED:** with no passthrough, a full cold compilation inside the mount takes at most 1.2 times the stock baseline.
* **Passthrough gate, AGREED:** when the mount holds the privilege and uses passthrough, the gate is 1.05 times.
* **Baseline, AGREED:** a full compilation of jj-vcs/jj at tag `v0.48.0` (commit `7c41378f`) on the same VM, same disk and same environment as the other benchmarks. The baseline is unchanged.
* **Measurement, AGREED:** at least five interleaved runs per side, with the median and the spread reported. Cold means caches dropped and no sccache. The job count is fixed and the build profile is the same on both sides.
* **Snapshot gate, AGREED:** a build whose outputs are in ignored directories causes zero snapshots, so `WorkspaceDirty` is never sent and the snapshot walk has no overlay entry to read.
* **No fallback, AGREED:** the acceptance test builds inside the mount, with `target/` in the mount. A build with the target directory outside the mount does not count as passing.
* **Classification parity, AGREED:** for the same paths and rule files, stock jj and jjfsd's classifier put every path in the same class. Any difference fails the suite.
* **Write-ahead log case, AGREED:** the acceptance suite holds a case in which jjfsd is killed after it acknowledged a write and restarted, and the write must still be readable. It fails until the write-ahead log lands. It stays in the suite so the failure is visible.

### Test steps

1. Mount a workspace of jj-vcs/jj at `v0.48.0`. Confirm that `.gitignore` ignores `target/`.
2. Run `cargo build` in the mount, with the cold cache and the same environment variables as the baseline run. Record the wall time.
3. During the build, count `WorkspaceDirty` messages and snapshot requests. Both must be zero.
4. After the build, run `jj status` and confirm no changed path and no untracked path appears.
5. Run `jj new` to another commit and back. Confirm that `target/` survives with the same size.
6. Repeat the run in a stock checkout of the same tag on the same VM. Compute the ratio of the two medians.
7. Run the collision scenario above as an integration test and check `jj vfs overlay list`.
8. Record which I/O path the run measured: passthrough or the standard path.
9. Run the classification comparison: feed the same paths and rule files through stock jj and through jjfsd's classifier, and check that both put each path in the same class (overlay, tracked, or ordinary untracked). The set covers a tracked file that a rule matches, nested `.gitignore` files with negation, and the global and repository excludes.
10. Run the crash case: kill jjfsd after an acknowledged write, restart it and read the file. This case fails until the write-ahead log lands.

### Measurement plan

PROPOSED: the first measurement is the standard path, because most mounts lack the privilege. The passthrough run follows on a mount that holds it, and each reported ratio names the path it measured.

PROPOSED: the baseline run follows: a cargo build through the mount with no classification, where every file takes the plain backing path and `target/` is in the mount. It separates the FUSE cost from the classification cost. The ratio of that run to the stock baseline is the part of the budget that FUSE alone consumes.

PROPOSED: the second measurement runs as soon as the classification path exists, before the work that follows it (invalidation and the list command), with a matcher and no cache to give a worst case. A third measurement adds the per-directory cache. If a ratio exceeds its gate, profile the create path first: the matcher call, the cache lookup and the overlay file creation. Report the baseline, the mount time and the ratio for each run, and the number of create calls in the build.

The gates are limits, not predictions. The measurements decide whether the kernel cache settings, which are open, are needed to meet them.

## Risks

* **FUSE I/O during a build:** a cargo build issues many small reads, writes and lookups, and each crosses the FUSE boundary. This risk is larger than the matcher and is not addressed by the overlay. The baseline measurement quantifies it. The kernel cache settings (entry and attribute timeouts, readdirplus) are open, and passthrough has the limits stated in Data placement. Both affect the gates.
* **Passthrough needs a privilege:** the standard path gate of 1.2 is the one most mounts meet, and granting `CAP_SYS_ADMIN` to jjfsd is a decision the owners have not taken.
* **Matcher cost on the create path:** every create in a non-ignored directory runs a matcher call. The cache bounds the rebuild of the matcher chain to one per directory, and the measurements test the total.
* **Rule drift between jjfsd and jj-daemon:** both link jj-lib, so a version mismatch changes answers. The settings message carries the jj-lib version, and attach fails on a mismatch.
* **Hidden copies grow unseen:** a checkout that hides a copy leaves bytes that no snapshot shows, and nothing bounds them. `jj vfs overlay list` shows them.
* **Full disk reaches more than the overlay:** with no quota, a build that fills the disk can also stop the jj store and snapshot staging from writing.
* **Lost writes until the log lands:** a restart of jjfsd moves staging aside, so writes acknowledged before a crash can be lost until the write-ahead log exists.
* **Reclassification stalls a snapshot:** a root invalidation marks the whole tree. The walk then evaluates every entry once, which costs time on a large workspace and happens only after a settings or excludes change.
* **Restart scan cost:** the attach scan visits every overlay entry, and a large `target/` makes attach slow. The measurement of attach under load covers it.

## Implementation plan

Each step is small enough to test alone and lands as its own change.

1. **Move to jj-lib 0.48.0.** This step is a separate pull request. The current pin is 0.43.0 (root `Cargo.toml`, line 19). Update jj-vfs to 0.48.0 as a caret requirement, the same form jj-commit-cloud uses, so jjfsd and jj-daemon link the same matcher as the fork. Test: the workspace builds and a unit test builds a matcher from a string.
2. **Baseline measurement.** Run the cargo build through the mount with no classification on the standard path, and on passthrough where a mount holds the privilege. Compare with the stock baseline using the measurement rules above. Test: the run completes and the ratio is recorded.
3. **Settings message.** Add `Settings` as the reply to `ControlAttach`, from jj-daemon to jjfsd, with the ignore bytes and the jj-lib version, and the helper in jj-daemon that returns them. Test: attach with a different version fails with an error naming both versions.
4. **Mount after attach.** Reorder `main.rs` so the mount is served after the settings are applied, and jjfsd exits with an error when jj-daemon cannot be reached at startup. Test: startup without jj-daemon exits with an error and mounts nothing, and a lost stream keeps the mount.
5. **Excludes check.** Stat the excludes files before each snapshot request and resend the settings on change. Test: editing the global excludes file changes the next snapshot.
6. **Matcher cache.** Build and cache per-directory matchers from the base tree and from jjfsd's own writes of `.gitignore`. Test: a nested `.gitignore` with negation gives the stock answer.
7. **Overlay store.** Add the overlay directory and a data type for entries. Test: write, read and delete an overlay file.
8. **Classify at create.** Route creates through the matcher and keep overlay entries out of the dirty set. Test: creating an ignored file sends no `WorkspaceDirty` and leaves the snapshot empty.
9. **Classification measurement.** Run the compilation gate with the uncached path, then with the cache. Report the ratios.
10. **Checkout and the collision.** Show the committed version over a hidden copy and bring the copy back when the path is untracked. Test: the scenario above, and a tracked file inside an ignored directory stays tracked.
11. **Invalidation and reclassification.** Mark prefixes on `.gitignore` edits, checkouts and settings changes, and reclassify at snapshot. Test: a rule removed from `.gitignore` promotes the file.
12. **Promotion and the untracked class.** Move a file from the overlay to staging with `rename`. Add the untracked list message, with jj-daemon applying auto-track and size. Tests: a large promoted file stays untracked and survives a checkout, and a crash right after the promotion rename leaves the file in staging or in the overlay, never in neither.
13. **Renames across the boundary.** Walk and classify moved subtrees. Test: a directory moved from an ignored to a non-ignored path produces new files.
14. **Untrack keep flag.** Add the flag to the checkout request and move kept files into the overlay. Test: `jj file untrack` on an ignored tracked path leaves the file readable and prints nothing, and a normal checkout to a tree without the path deletes it.
15. **Lifetime and restart.** Keep the overlay across restart, rebuild its state by scanning at attach, and delete it with the workspace. Test: restart jjfsd and read an overlay file, and the scan hides a path that the base tree tracks.
16. **Overlay command.** Add `jj vfs overlay list` and `jj vfs overlay delete` to the fork's jj CLI, with the requests to jj-daemon and jjfsd. Test: list shows a hidden copy and delete removes it.
17. **Final measurement and gates.** Run the full acceptance steps against the cached build.
18. **Write-ahead log (stretch).** Land the log so the crash case in the acceptance suite passes.

## Open items

* **Kernel cache settings:** OPEN. Entry and attribute timeouts and readdirplus for the mount. Recommended default: measure with longer timeouts and readdirplus on, and keep them only if the baseline ratio improves.
* **`mmap` on ignored files:** OPEN. Build tools map object files. Recommended default: support shared and private mappings through the normal FUSE path and test with the cargo build in the acceptance run.
* **Settings timeout:** OPEN. Measure attach under load before fixing the 3-second value. Recommended default: keep 3 seconds until a measurement shows failures.
* **Untracked files in staging on restart:** a reviewer found that untracked files whose bytes sit in staging move aside on restart. This is the write-ahead log case, covered by the AGREED stretch goal in [Write-ahead log](#write-ahead-log). Until the log lands the case fails in the acceptance suite.
* **Size limit applied after upload:** a reviewer found that the size limit is applied by jj-daemon after jjfsd has uploaded a large file. PROPOSED: send the limit in the settings message and skip the upload for files over it.
* **Overlay list and delete relay:** OPEN. The requests go through jj-daemon today in this design. Whether jjfsd should serve them directly is not decided. Recommended default: keep the relay until the CLI has a reason to reach jjfsd without jj-daemon.
