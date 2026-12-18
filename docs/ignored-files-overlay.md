# Ignored Files Overlay

## Summary

jjfsd keeps ignored files, such as build output in `target/`, in a local overlay that no snapshot reads and nothing uploads. Without it, jjfsd records every write as a dirty entry, so a build inside a mount floods each snapshot and upload. jjfsd decides at create time, with jj-lib's own `.gitignore` matcher linked in, so a create needs no request to jj-daemon, and the result follows stock jj: a path the working-copy commit's tree tracks stays tracked, and the rest is ignored when the excludes and the `.gitignore` files on disk say so.

The overlay is built in a stack of pull requests: the reserved overlay directory (#142, merged), the matcher (#145), the overlay itself with its index and restart (#150), FUSE options and passthrough in the core (#143, #144), passthrough for overlay files (#152), the settings at attach (#149), the excludes (#151), the untrack keep (#153), clean file times across restart (#154) and hard links between ignored files (#155), with the jj-daemon side in the fork. The jj-vfs pull requests are one linear stack, merged in the order given in [Implementation plan](#implementation-plan), which also maps each step to its pull request.

Three gaps remain. The write-ahead log is not built, so a jjfsd restart still moves writes to tracked files that no snapshot saw into `lost-`. It is not a priority for the first release. The untracked class and the size check before upload are deferred, so a file that stops being ignored is always snapshotted, whatever its size (see [Known limits](#known-limits)). FUSE passthrough needs `CAP_SYS_ADMIN`, so most mounts run on the standard I/O path, and its 1.2 times gate is the one most mounts face.

Labels: AGREED marks a decision the owners took. Built marks a behavior that exists in the code of the pull requests named. PROPOSED marks a design choice that still needs a reviewer's pick. OPEN marks a question with no choice yet. [V] marks a claim verified in source, with the path. The full list of decisions is in [Decision record](#decision-record).

## Current behavior on main

### Stock jj

Stock jj is the reference behavior. jj-daemon is built from the team's fork of jj, on jj-lib 0.48.0.

* **Matcher:** `jj_lib::gitignore::GitIgnoreFile` has the public functions `empty`, `chain`, `chain_with_file`, `matches_file` and `matches_dir`. It wraps `gix_ignore::Search`, which cannot be serialized, so a compiled matcher cannot cross a process boundary. [V]
* **Chaining:** the snapshot walk in `local_working_copy.rs` reads the `.gitignore` of each visited directory and chains it onto the parent's matcher. The reading function is private to that crate. [V]
* **Ignored directory:** if `matches_dir` is true and the path is not force-tracked, the walk visits only already-tracked paths below it through `visit_tracked_files`. A `.gitignore` inside an ignored directory has no effect. [V]
* **New ignored file:** a file with no current state that matches an ignore rule is skipped. A file with a current state stays tracked even if a rule matches it. [V]
* **Auto-track and size:** a new file that fails the auto-track fileset stays untracked with reason `FileNotAutoTracked`, and one larger than `snapshot.max-new-file-size` (default "1MiB") with reason `FileTooLarge`. [V]
* **Base ignores:** `base_ignores` in `cli/src/cli_util.rs` chains the file named by `core.excludesFile`, falling back to `$XDG_CONFIG_HOME/git/ignore` or `$HOME/.config/git/ignore`, and then `.git/info/exclude`, when the backend is git. It returns a compiled matcher, not file bytes. [V]
* **`jj file untrack`:** removes the paths from the tree, resets, snapshots, and fails with "'x' is not ignored" when a path comes back. On success it prints nothing and the file stays on disk. [V]
* **Snapshot before checkout:** stock jj snapshots the working copy before it checks out another commit, so a tracked file with unsaved edits is saved first. [V]

### jjfsd

* **Dirty state:** [crates/jjfsd/src/overlay.rs](../crates/jjfsd/src/overlay.rs) keeps a per-workspace `gen` counter. Written bytes live in staging files under `<state dir>/staging`. [V]
* **Crash handling:** on every start `Overlay::new` moves `staging` and `pins` (`LEFTOVER_DIRS`) to `<state dir>/lost-<unix seconds>/`. `<state dir>/overlay` (`OVERLAY_DIR_NAME`) is reserved for ignored files and never moved (#142). No write-ahead log exists. [V]
* **Protocol:** [jjfsd.proto](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto) states that a snapshot carries every changed path with no ignore filtering. `ControlFromDaemon` holds `SnapshotRequest`, `CheckoutRequest` and `trace_context`. [V]
* **Startup order:** `main.rs` mounts before it runs the `Control` stream. [V]
* **Library version:** the workspace manifest pins jj-lib 0.48.0 ([Cargo.toml](../Cargo.toml)), the same version as the fork. [V]

## Requirements

* **a. Tracked files stay tracked:** a file that is in the commit and matches an ignore rule stays tracked, and its edits are snapshotted.
* **b. Ignored entries survive a checkout:** moving the workspace to another commit keeps ignored files and directories in place, including a build directory.
* **c. Ignored entries stay out of snapshots and uploads:** a snapshot lists no ignored entry, jjfsd uploads none of their bytes, and `WorkspaceDirty` does not fire for them.
* **d. Placement, lifetime, cleanup, disk full:** ignored bytes have a defined location, a defined lifetime, and a defined failure when space runs out.
* **e. Performance:** a cold compilation inside the mount takes at most 1.2 times the stock baseline on the standard I/O path, and at most 1.05 times with passthrough.

## Options for who evaluates ignore rules

| Option | Evaluator | Create-path cost | Fidelity to jj | Verdict |
| --- | --- | --- | --- | --- |
| A | jj-daemon, per directory, over RPC | One round trip per new name, or per directory with a cache | Exact | Rejected |
| B | jjfsd, with a hand-written `.gitignore` parser | None | Drifts from jj semantics | Rejected |
| C | jjfsd, with jj's matching code as a library | None | Exact, same code | Chosen |

**Option A.** jjfsd holds the uncommitted bytes of `.gitignore` files, so jj-daemon would have to ask jjfsd for them while jjfsd waits for the answer on the create path. That call is circular.

**Option B.** Git and jj differ on negation, anchoring, directory-only patterns and nested files, and every fix in jj would need a copy.

**Option C.** jjfsd links jj-lib and runs the same matcher as `jj status`. jj's matching code then sits in jjfsd, an exception limited to ignore matching. The auto-track fileset stays in jj-daemon. AGREED and built (#145): option C. Other VFS implementations keep their own ignore logic.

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
    Rules("Classifier<br/>per-directory matchers"):::cache
    Dirty("Dirty set<br/>and WorkspaceDirty"):::state
    Ovl[("overlay/data<br/>and overlay/index")]:::store
    Jd("jj-daemon<br/>settings and snapshots"):::client

    App --> Fuse --> Daemon
    Daemon --> Rules
    Daemon -->|"not ignored"| Dirty
    Daemon -->|"ignored"| Ovl
    Jd -->|"Settings"| Daemon
    Dirty -->|"snapshot"| Jd

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```

Built (#150): jjfsd owns three structures for ignored paths.

* **Classifier:** one per workspace, in `crates/jjfsd/src/classify.rs` (#150). Core backends never learn their own inode, so the classifier keeps its own model keyed by directory inode: each directory's parent, name and `.gitignore`, a compiled matcher cached per directory, and the set of overlay entries. [V]
* **Overlay store:** the bytes of ignored files under `<state dir>/overlay/data`, and an append-only index of entries in `<state dir>/overlay/index` (see [Data placement and the index](#data-placement-and-the-index)).
* **Overlay generation:** an overlay file or symlink carries the generation `u64::MAX`, which no counter hands out, so it takes no generation, raises no dirty signal, the snapshot walk skips it and checkout keeps it. [V]

jj-daemon owns the settings and the commit and never sees overlay entries. The protocol changes in two places: the `Settings` message and the keep list on the checkout request.

### Classification

AGREED and built: tracked and ignored are separate questions. Tracked status comes from the working-copy commit's tree, decided by path, and only a file or symlink in the tree tracks a new file or symlink, as stock jj tracks files only. Ignored status comes from the rule files.

| | Ignored | Not ignored |
| --- | --- | --- |
| Tracked | A committed file that a later rule matches stays tracked, and its edits are snapshotted | An ordinary source file in the commit |
| Untracked | Build output such as `target/app.o` goes to the overlay | A new source file. Until the untracked class lands, every reported file is added |

Any doubt keeps data visible: an unreadable `.gitignore`, a path that is not a valid repo path, or rules not known yet answer "not ignored", so the entry becomes dirty and is never hidden from a snapshot. [V] (`classify_new` in `writable.rs`)

### Ignore sources

AGREED and built (#145, #151): the rules follow stock jj and are not taken from the commit. The excludes are the base rules, with the lowest precedence, then each directory's `.gitignore` on disk from the root down; a directory that matches makes everything below it ignored, and a `.gitignore` inside it has no effect. jjfsd reads the same files as stock jj with a git backend:

* **Repository files:** every `.gitignore` in the mount, including those jjfsd itself writes. A write to a `.gitignore` updates its rules at once.
* **Global excludes:** the file named by `core.excludesFile` (found in the system, global and repository git configuration, `include` and `includeIf` directives followed as when gix opens the repository), or `$XDG_CONFIG_HOME/git/ignore`, or `$HOME/.config/git/ignore`.
* **Repository excludes:** `.git/info/exclude` of the backing repository.

Built (fork #99): jjfsd cannot read the excludes itself: they live in the user's git configuration and in the backing repository, which jjfsd never opens. jj-daemon resolves them with `base_ignore_files`, a helper next to `base_ignores` that returns the paths and bytes of the same files `base_ignores` chains, and sends the bytes in `Settings`. The `$XDG_CONFIG_HOME` and `$HOME` fallback uses the client's environment as forwarded to jj-daemon.

AGREED and built (fork #100): the excludes are checked before every snapshot request. jj-daemon resolves the paths again, stats each candidate (size, mtime, ctime, device, inode), reads a file only when its stat changed, and sends `Settings` again first on the same queue when the bytes differ. The check is strict, as in stock jj: an excludes file that exists but cannot be read, or a git configuration that does not parse, fails the command with the path and sends no snapshot request until it is fixed. At attach, which must not unmount a clean mount, the unreadable file is left out with a warning, and an unparseable configuration leaves out the user's excludes (the repository's `info/exclude` stays), also with a warning. A file read within 2 s of its mtime or ctime is read again by every check. Measured cost: about 1.6 ms per command.

### Settings at attach

AGREED and built (#149, fork #99): `Settings` is field 4 of `ControlFromDaemon` and the first message jj-daemon sends on a `Control` stream, as the reply to the attach. It carries:

* **Excludes:** the global and repository excludes, each with its origin and bytes, lowest precedence first.
* **jj-lib version:** the version jj-daemon is built with. jjfsd reads its own from `Cargo.lock` at build time, and fails the attach with an error naming both versions when they differ, because both sides must link the same matcher.

Serving order, built:

* **Startup:** jjfsd opens the `Control` stream first and mounts only after the first `Settings`. If jj-daemon cannot be reached, sends nothing within 3 seconds of the stream opening, sends another message first, or has another jj-lib version, jjfsd exits with an error and mounts nothing.
* **Mid-session:** a failed re-attach keeps a mount that holds unsnapshotted writes and retries, as on main. A jj-lib mismatch is an error by design: jj-daemon and jjfsd are upgraded together and restarted together, and jjfsd never loses a write to it. jjfsd first stops taking writes (every change fails with `EROFS`, hard links included, and one already in flight finishes and counts), then checks. A mount with no unsnapshotted write exits and unmounts. A mount with unsnapshotted writes stays mounted read-only, keeps them readable, and asks again every 30 seconds, so a matching jj-daemon takes the snapshot and lifts the read-only state. To keep those writes after a jj-daemon upgrade, start again the jj-daemon version that matches the running jjfsd, let it take the snapshot, then stop jjfsd and upgrade and restart both; a restart of jjfsd, alone or together with the new jj-daemon, before that snapshot moves the writes to `lost-` (the new jj-daemon cannot snapshot the old jjfsd). The same text is in the log message, the README, the proto and the module comment. Each attach replaces the settings, which live in memory only.
* **Not covered by the read-only state:** a store through a shared writable mapping (`mmap`) that the kernel took into its page cache before the switch. The kernel sends the write later; it then fails with `EROFS` and is visible only to a process that calls `msync` or `fsync`. Listed in [Known limits](#known-limits).
* **Ordering:** a resent `Settings` is queued with the requests, so a snapshot that follows it walks with the new rules. A create that races an excludes change is treated as doubtful (dirty). (#151)

The size limit is not sent; it comes with the untracked class.

Limitation: one jj-daemon runs per OS user and serves all of that user's mounts, so every mount gets the same global settings. A different `$HOME` (sudo with a preserved environment, environment overrides, containers) or `$XDG_CONFIG_HOME` under one uid is not supported yet. The fix, if it is needed, is to carry the client's config location in the attach, so that jj-daemon reads the global settings per workspace.

### Classification at create time

Built (#150): when FUSE creates a file, directory or symlink, or renames an entry into a directory, the directory asks the classifier before it records anything.

1. Decide whether the tree tracks the path. If so, the entry is normal.
2. Find the parent's matcher in the cache. A cached matcher is reused only while every `.gitignore` from the root down still has the version it was built with; otherwise the chain is rebuilt from the root and cached again.
3. If the path is ignored, mark the entry as an overlay entry, write its index line, and return. It takes no generation, sends no `WorkspaceDirty`, and the snapshot walk skips it.
4. Otherwise record the entry as dirty, as before.

Everything created below an overlay directory is an overlay entry. A dirty entry renamed to an ignored path stays dirty until the next snapshot, which moves it into the overlay if nothing tracks it (see [Rule changes](#rule-changes-and-reclassification)).

### Rule changes and reclassification

Built (#150, #151): a change to a `.gitignore` (written, replaced, removed, moved, checked out) or `Settings` with different excludes bytes drops the affected cached matchers and sets one flag. The next snapshot then re-evaluates every overlay entry top-down before it walks:

* An overlay entry that no longer matches becomes a normal entry with a real generation, so this snapshot reports it and the checkout that follows retires it like any dirty entry. Its bytes stay in the same data file, which serves as its staging file from then on. Its index record stays until that checkout retires the file, so a restart before the checkout brings the entry back as an overlay entry, even when its directory is gone from the tree (the restore recreates the directory), and the first snapshot promotes it again; a file that was durable for weeks never becomes volatile because a snapshot's operation did not land.
* An entry whose rules are in doubt stays an overlay entry and the re-evaluation stays pending. Nothing is promoted on a guess.
* A dirty file or symlink that the rules now ignore moves into the overlay, with one `rename` from staging into `overlay/data`, only if the base tree does not track it and no snapshot has reported it since the checkout that applied that snapshot. A reported entry stays dirty, because that snapshot's operation may track it.

Built: the reported-path set tags each path with the generation of the snapshot that reported it. A checkout that applies the snapshots up to generation `g` drops only the paths reported at or below `g`, so a later snapshot's paths survive a checkout of an earlier one. [V] (`note_reported` and `checkout_applied` in `classify.rs`)

A snapshot with no rule change does no ignore work. Equal excludes bytes change nothing.

### Untracked class

AGREED: the untracked class and the size check are deferred. Until they land, jj-daemon applies neither auto-track nor the size limit and commits every entry a snapshot returns. A promoted file is then always snapshotted, whatever its size.

Deferred design, PROPOSED: jj-daemon applies the auto-track fileset and the size limit when it snapshots, and tells jjfsd after each snapshot which paths stay untracked and why (`FileNotAutoTracked` or `FileTooLarge`), in a new message from jj-daemon to jjfsd. jjfsd keeps those entries as their own class: their bytes stay in staging, they do not count as dirty, and a checkout's retire step never drops them. `jj status` shows them as untracked with the stock reason, and a settings change re-evaluates them. AGREED with the class: `snapshot.max-new-file-size` is sent in the settings and jjfsd does not upload a new file over it. jj-daemon still applies auto-track after the upload, so a file that passes the size check and fails auto-track is uploaded and then rejected, a known gap.

### Data placement and the index

AGREED and built (#150): the overlay lives in `<state dir>/overlay`, on the same filesystem as staging, with no quota. [V] (`overlay_index.rs`, `overlay.rs`)

* **Data files:** one flat file per ignored file under `overlay/data`, named by a run id and a counter, holding its bytes and its times. A new overlay file gets its (empty) data file at create, so a line whose data file is missing belongs to an operation that never completed and loads as absent, never as an empty file.
* **Index:** `overlay/index`, one tab-separated line per change. It starts with a `version <n>` line (version 2 since `link`); an index without the line is version 1, and a jjfsd refuses an index of a newer version instead of dropping lines it does not know. Write-ahead rule: an operation that adds a line (create, mkdir, symlink, a rename into or within the overlay, chmod, a hard link) writes the line first and is refused with `ENOSPC` (or `EIO`) if it cannot, so nothing is acknowledged that a restart could lose. The lines are `set <path> <kind> <data> [<perm>]` (kind `f`, `x` for executable, `d` or `l`; data is the data file name or a symlink target; perm in octal), `mv <old> <new>` (an entry and everything below it), `rm <path>` (one entry) and `del <path>` (an entry and everything below it). #155 adds `link`, with the fields of `set`, for a further name of a file. Fields escape `\`, tab, newline and carriage return, so any UTF-8 name replays exactly.
* **No fsync per line:** a crash of jjfsd loses no line. A power loss can cost the tail; data files with no record then move to `lost-` at the next start, never deleted.
* **Failed appends:** a line that adds an entry is written before the operation, and a failure fails the operation (nothing to undo). The name is checked before the line is written, for `mknod`, `mkdir` and `symlink` as for `link`, so an operation on a name that exists never replaces that entry's record. If the operation then fails for another reason, an undo line is appended, and if that cannot be written the stale line stays: a file's line loads as absent, because its data file is missing, while a directory's or symlink's line brings the entry back (see [Known limits](#known-limits)). A rename that needs index lines is checked before anything is removed: `check_move_in` (see [Core contract additions](#core-contract-additions)) asks the destination directory, which refuses with `ENOSPC` if the index cannot take a line, so the refusal changes nothing, not even the target the rename would replace. A refused rename leaves both names as they were: a rollback, which gives a name back to the entry the same operation removed, is never refused for want of room. Removal lines are the exception: the removal is applied in memory first and its line queued; when an append fails (a full disk), the part of the line that reached the file is cut off again and the line stays queued, in order, for the next change, snapshot or shutdown. Only removal lines may use the 64 KiB reserve file. Only when the file may not hold a prefix of the lines (the cut failed) is it rewritten whole from memory.
* **Load:** replays whole lines only, so the fragment of a short write never removes another path. A start rewrites the index from the live entries only when that is needed: a record was dropped (its data file is missing, or it was set aside by a cut-short rename), the file holds garbage or a torn last line, or it holds more than twice the live entries plus 64 lines. When the rewrite fails (a full disk), the start keeps the index as it is and goes on with a warning, after cutting a torn last line off, which needs no room, so no line is ever appended to a fragment; whatever was dropped is dropped again at the next start. So the user can mount the workspace and delete the files that fill the disk. Only if the torn line cannot be cut does the start fail.
* **Compaction:** at a snapshot, when the index holds more than twice the live entries plus a slack of 64 lines, jjfsd rewrites it from memory through a temporary file, an fsync and a rename.
* **Deletes:** the data file of a deleted entry is removed only once its removal is on disk in the index (`FileBackend::gone`), so a crash never brings back a record without bytes, and restarts do not fill `lost-` with build leftovers.

Reads and writes of overlay files go to the data file, through the standard FUSE path or through passthrough.

### FUSE passthrough

AGREED and built (#144, #152): passthrough is on by default (`AdapterConfig::passthrough`) and used for overlay files only, at open and at create. Every other file, including dirty files, symlinks, directories and `.gitignore`, takes the standard path, because jjfsd must see each write to a file a snapshot may record. jjfsd has no switch for it today.

* **Fallback:** registering a backing file needs `CAP_SYS_ADMIN` in every kernel release checked (6.15 through the 7.4 pre-release). `EPERM` turns passthrough off for the session and serves that open on the standard path. `ELOOP`, `EBADF`, `EOPNOTSUPP` and `EINVAL` stop offers for that inode; other errors serve that one open on the standard path. A failed registration never fails the user's open.
* **One path per inode:** the kernel refuses to mix passthrough and standard opens of one inode. An inode with a standard open gets no offer, and a live registration is reused by every open. An open that offers a different backing file while a registration is live fails with `EBUSY`.
* **Held files:** from the offer to the inode's last release, an overlay file is held: a rule change, a rename out of an ignored directory or a checkout that tracks its path does not promote it while the kernel can write to it behind jjfsd. The promotion happens after the last release, and the next snapshot uploads the final bytes with a real generation. While a promotion waits over a tracked path, snapshots report that path unchanged, never deleted.
* **Writes after release:** a shared mapping made through passthrough outlives the handle, and linkers write output this way. A data file ever handed to the kernel is treated as one that may change behind jjfsd for the rest of its life: its content is compared with a digest taken when a snapshot pinned it, before a checkout retires it and before a later snapshot re-pins it, and a difference or an unreadable file counts as a write. Its pin is a copy, and a checkout that would delete it moves it to `lost-`. A file restored from the index counts as handed out only when its state directory ever lent a data file to the kernel, since a restart does not end mappings. jjfsd records that in a `lent` marker file in the state directory, written durably before the first offer reaches the kernel (if it cannot be written, no offer is made) and removed again if every offer of that run was refused, so a mount without the privilege leaves no trace. A state directory without the marker, the usual case without `CAP_SYS_ADMIN`, restores plain files: they are hard-linked for uploads and deleted, not copied and set aside, when a checkout retires them. [V] (`jj_file.rs`)
* **Read-only gate:** the gate forwards the passthrough calls, so passthrough works on a writable mount. While the mount is read-only, no new backing file is offered: the open is served by jjfsd and a write through it gets `EROFS`. A file handed to the kernel before the switch stays writable until it is closed. That is deliberate: passthrough applies only to ignored overlay files, which a snapshot never takes, while the gate protects unsaved writes to tracked files. An offer is made under the gate's guard, so one in flight when the switch comes either completes first and counts as handed over, or is refused. Listed in [Known limits](#known-limits).
* **Kernel caches:** the next standard open of an inode that was on passthrough drops its cached pages, and the last passthrough release invalidates its cached attributes.

AGREED: the kernel writeback cache stays off by default. It holds acknowledged writes in kernel memory, and a jjfsd crash drops them. If passthrough and writeback are both requested, passthrough wins. #143 adds writeback as an option, documented as unsafe for jjfsd.

### Kernel cache invalidation

The mount gives the kernel entry and attribute timeouts of one hour. Built (#150, #155): every step that changes what a name refers to invalidates that entry, not only checkout steps. [V] (`checkout.rs`, `snapshot.rs`) This covers an overlay entry replaced by a tree entry of another kind and a linked name split off by a snapshot, cases where review found lost writes. Each such case has an acceptance test through a real mount, because tests that drive `VfsCore` directly cannot see the kernel's cache, for example `a_checkout_replacing_an_ignored_entry_with_another_kind_leaves_no_stale_entry` and `a_snapshot_that_splits_a_linked_name_off_leaves_no_stale_entry`. One window remains (see [Known limits](#known-limits)).

### Lifetime and restart

* **Lifetime, AGREED and built:** the overlay directory survives unmount and restart, and so does an ignored file that a snapshot promoted, until the checkout that retires it. `Overlay::new` still moves `staging` and `pins` into `lost-`, and never the overlay.
* **Rebuild, built (#150):** at start jjfsd replays the index. Each directory hydration adds the entries below it back, marked as overlay entries, and the first snapshot first hydrates every directory that holds a pending entry, then re-evaluates them against the restarted tree's rules. Entries below a directory the tree no longer has bring the directory back as a local one, as stock jj keeps a directory that holds ignored files.
* **Nothing deleted:** data files with no record, records set aside by a rename a crash cut short, and records whose path the tree now holds with another kind move their bytes to `lost-` with a warning. A recorded file whose path the tree now holds as a file shows its bytes as a change to the tracked file, as at a checkout.
* **Metadata:** an overlay file keeps its mode bits (in the index) and its times (on its data file). An overlay directory keeps its mode bits too, but not its times: it shows the default of the directory that restores it. A tracked directory, file or symlink keeps its time across a restart, stored in the clean-times file (a directory's is the time of its last change of entries, under its tree id).
* **Settings, AGREED:** kept in memory only and received again at each attach.

### Hard links

Built (#155): cargo hard-links build scripts and binaries. When jjfsd refused `link` with `EPERM`, cargo copied each build script, and the copy's writable descriptor could be inherited by a forked compiler process, which made the exec of the build script fail with `ETXTBSY` from time to time.

* **Where allowed:** only from an overlay file or symlink to a name the classifier ignores where it is. Linking a tracked or changed file, to a visible name, or `.gitignore` fails with `EPERM`, so no hard link spans tracked and ignored files. jj trees have no hard links.
* **Storage:** both names are one inode with one data file. Each further name is a `link` index line; records naming the same data file are one inode, and compaction keeps them. The index is format version 2, so an older jjfsd refuses it instead of dropping `link` lines.
* **Lifetime:** unlinking or renaming over one name removes only that name. The bytes go only when no name and no handle is left, and are never set aside while any record names them.
* **Renames:** a rename or exchange moves a linked name, or a directory holding one, only where each linked name stays ignored, judged by the rules above the destination and the rule files inside the moved directory, which move with it. Elsewhere it fails with `EXDEV` before anything changes, decided by `DirectoryBackend::check_move_in`, and `mv` copies instead.
* **Class changes:** a name that a rule change makes visible is split off by the next snapshot into a file of its own with a copy of the bytes. If the copy fails, the name stays hidden and the next snapshot retries. A name whose path a checkout tracks gives way to the tree, and the other names keep the bytes.
* **Restart:** names are linked back at start, before the mount is served. A name whose directory cannot be read waits for a later snapshot; a new entry the user makes at a waiting name takes the name.

### Clean file times across restart

Built (#154): a tracked file has no timestamps in the tree, so jjfsd shows the time of its first `stat`. Before #154, every clean file showed the mount time after a restart, and the first `cargo build` recompiled every local crate.

* **Store:** an append-only `<state dir>/clean-times` records the path, content id, executable bit and time of each clean file jjfsd has shown a time for. A record applies only while the path has the same content id and executable bit; otherwise the file gets the clock.
* **Never backwards:** a record on disk is never older than the newest time jjfsd has shown for that path since. Every step that shows a new time (a clean file turning dirty, a create, rename or unlink at the path, a checkout that retires or creates a node) stores it or writes a tombstone, so `jj restore` of an edit or a delete and recreate never brings back an older time.
* **Cost:** only files that were stat'ed are recorded; ignored build output never writes. Tombstones are fsynced in batches and once per checkout. The file is compacted at start and when it holds more than twice the live records plus 1,024 lines, and keeps at most a million paths. Losing it costs only rebuilds, never data.

### Write-ahead log

AGREED: "lose a write" means a process crash only. Power loss and kernel crash are out of scope, so no `fsync` is required before a reply.

AGREED: the write-ahead log is a stretch goal and not a priority for the first release. It is not built. Overlay entries do not need it: the index already brings them back. Writes to tracked files and new untracked files that no snapshot saw are still in staging, which a restart moves to `lost-`. The acceptance case for this stays in the suite and fails until the log lands.

AGREED: the attach request carries an instance id. The same value means that jjfsd still holds every dirty entry it held at the earlier attach that no checkout has retired. With the log, a restarted jjfsd still holds writes, so the log must keep the instance id with them; otherwise jj-daemon merges writes jjfsd still holds and reports again, which gives avoidable false conflicts. PROPOSED: the log stores the id in its header and appends a record each time jjfsd draws a new one; a restart restores the last id only if every record replays. The log also keeps the reported-path set.

### Disk full

AGREED and built: no overlay quota and no eviction. A write to a full disk returns `ENOSPC` to the process. jjfsd never evicts an overlay file on its own. An operation that adds an entry whose index line cannot be written is refused with `ENOSPC` (see [Data placement and the index](#data-placement-and-the-index)); a failed removal line is queued and written later; a refused operation changes nothing, rename included; and jjfsd starts on a full disk (it keeps the index and warns).

### The overlay command

AGREED, deferred: `jj vfs overlay list` and `jj vfs overlay delete`, subcommands of the jj CLI in the fork. Until they land, the overlay store is inspected on disk: `overlay/index` names each entry and its data file. PROPOSED: the requests go from the jj CLI to jj-daemon, then over the `Control` stream to jjfsd. `list` prints overlay entries and leftovers in `lost-` with paths and sizes; `delete` removes the named entries.

### Core contract additions

The overlay adds these hooks to core_vfs_reimpl, each with a default that keeps other filesystems unchanged. The owners approved them.

| Hook | Default | Purpose |
| --- | --- | --- |
| `Filesystem::supports_passthrough` | `false` | The adapter requests the passthrough capability only for a filesystem that offers backing files (#144) |
| `Filesystem::backing_file` | none | Offers a backing file for an `open` or `create` (#144) |
| `FileBackend::backing_file`, `backing_file_unused` | `None`, no-op | A file offers its data file, and learns when the offer was declined (#152) |
| `DirectoryBackend::remove_child_to_move` | `remove_child` | Tells a directory that a removal is the first half of a rename, so the entry's record is kept (#150) |
| `FileBackend::gone` | no-op | The file lost its last name for good and no handle is open, so its bytes can go (#150) |
| `DirectoryBackend::link_child` and `VfsCore::link` | `EPERM` | Hard links (#155) |
| `DirectoryBackend::check_move_in` | allow | Lets the destination refuse a rename before anything is removed: a linked name that would become visible (`EXDEV`), or an index with no room for the lines it needs (`ENOSPC`) (#155) |

[V] (`crates/core_vfs_reimpl/src/backends/directory_backend.rs`, `file_backend.rs`, `filesystem.rs` on the pull request branches)

## Behavior in edge cases

### Checkout collision

Built (#150), following stock jj: a build writes `gen/config.rs`, which a rule ignores, and a teammate's commit later adds a tracked `gen/config.rs`.

```text
1. Tree T1 ignores gen/. The build creates gen/config.rs (local bytes L). It goes to the overlay.
2. jj-daemon sends CheckoutRequest(T2). T2 tracks gen/config.rs (committed bytes C).
3. The overlay entry becomes a normal entry at the tracked path. A read returns L.
4. The next snapshot reports gen/config.rs as modified, with L, and uploads it.
5. If T2 has a directory at gen/config.rs instead, the tree wins: L moves to lost-, never deleted.
```

The local bytes win because a mount holds one entry per name and no local bytes may be lost without a trace. A local secret such as `.env` is uploaded once a commit tracks its path; stock jj records it too. OPEN, raised in review: whether to keep this or show the committed version and keep the local copy hidden. That needs a hidden-copy store and the overlay command to find the copies, and is a product decision.

A normal checkout to a tree without a tracked path deletes the file, as stock does. Only `jj file untrack` keeps a file.

### Ignored directory with tracked files

Built: tracked status is decided by path, so a tracked file below an ignored directory stays tracked and its edits are snapshotted. A new file below the directory is an overlay entry, as stock jj skips it.

### Directories with ignored and tracked parts

Built: a directory can hold both kinds, such as `src/` with a rule for `*.o`. Each child is classified by its own name; overlay entries are ordinary nodes of the directory, marked in the classifier, so a listing needs no merge and a name exists once. A tracked directory that a checkout removes while it still holds ignored files stays visible with them, as in stock jj, also after a restart.

### Directory renames

Built: a rename runs in one call under the store lock, so no other FUSE operation sees it half done. A directory moves as one inode; the overlay entries below it move with one `mv` index line.

* **Overlay directory to a non-ignored path:** the directory becomes a normal entry, and what is below it is classified on its own at the next snapshot.
* **Normal directory to an ignored path:** dirty entries below it stay dirty until the next snapshot, which moves into the overlay those that nothing tracks.
* **Linked names:** a rename that would make a linked name visible fails with `EXDEV` (see [Hard links](#hard-links)). Other renames across the boundary succeed.
* **Crash:** a crash in the middle of a rename sends that entry's bytes to `lost-` at the next start.

### Rename or move between classes

* **Ignored to non-ignored, untracked in the base:** the entry becomes normal at once and is reported by the next snapshot.
* **Dirty file to an ignored name:** it stays dirty until the next snapshot, which moves its bytes into the overlay unless the base or a snapshot since the last checkout holds the path. If the base tracked the old path, its removal is reported.
* **Clean tracked file to an ignored name:** as in stock jj, the old path counts as deleted (the deletion goes to the next snapshot) and the new name is ignored, so the next snapshot moves the file into the overlay with its current bytes. The committed content stays in the tree it came from. A dirty tracked file renamed this way brings its unsaved bytes into the overlay; they are never dropped.

### jj status

Built: `jj status` runs a snapshot, so overlay entries do not show. Once the untracked class lands, a promoted file that fails auto-track or the size limit shows as untracked with the stock reason.

### jj file untrack

AGREED and built (#153, fork #101): `jj file untrack` on an ignored tracked path removes the path from the commit, keeps the file on disk as an overlay entry, and prints nothing.

* **Check first:** jj-daemon checks every path against the excludes and each directory's `.gitignore` from the tree the command's snapshot recorded. A path that is not ignored fails with stock jj's "'x' is not ignored.", and no operation is written. Conflicted paths are refused.
* **Keep list:** the command's checkout carries `CheckoutRequest.keep_paths` (field 5), the exact paths to keep. No other checkout carries a keep list. jjfsd announces `checkout.keep_paths` in `ControlAttach.capabilities` (field 4), and jj-daemon refuses untrack against a jjfsd that does not.
* **Keeping:** a first pass copies each kept file's current bytes into the overlay, including writes newer than the snapshot; a failure in it changes nothing and removes the copies. A second pass turns each node into an overlay entry in place: same inode, open handles keep working, recorded in the index before the checkout answers. jjfsd does not decide there whether a rule ignores the path: it marks the rules as changed, so the next snapshot re-evaluates every overlay entry. If a record cannot be written, the checkout fails and publishes nothing; the tree still tracks the path, so the next snapshot promotes the entry again and reports its edits, and the file stays tracked and visible with its bytes in place.
* **Refused:** `--ignore-working-copy` and `--at-op` fail with stock's "This command must be able to update the working copy.", since the file could not be kept. A `.gitignore` that ignores itself, a conflicted `.gitignore`, a workspace with `snapshot.auto-track=none()`, and a large file that `snapshot.max-new-file-size` keeps out are refused where stock would allow them, because the rules come from the tree the snapshot recorded. Several paths work in one command, including paths with spaces (`jj file untrack "my file.env" local.env`).
* **Times:** a clean file keeps the times it shows, as stock jj leaves the file alone, and they are recorded for a restart; the untrack does not move its mtime, so a build that depends on the file does not rerun.

A normal checkout to a tree without the path deletes the file, as stock does.

## Performance and acceptance

### Gates

* **Standard path gate, AGREED:** with no passthrough, a full cold compilation inside the mount takes at most 1.2 times the stock baseline.
* **Passthrough gate, AGREED:** with passthrough active, 1.05 times.
* **Baseline, AGREED:** a full compilation of jj-vcs/jj at tag `v0.48.0` (commit `7c41378f`) on the same VM, disk and environment.
* **Measurement, AGREED:** at least five interleaved runs per side, median and spread reported. Cold means caches dropped and no sccache.
* **Snapshot gate, AGREED:** a build whose outputs are in ignored directories causes zero snapshots.
* **No fallback, AGREED:** the build runs inside the mount, with `target/` in the mount.
* **Classification parity, AGREED and built:** for the same paths and rule files, stock jj's chaining and jjfsd's classifier agree; #145 and #151 hold parity tests, including a randomized one.
* **Write-ahead log case, AGREED:** a case kills jjfsd after an acknowledged write to a tracked file and restarts it. It fails until the log lands.

### Test steps

1. Mount a workspace of jj-vcs/jj at `v0.48.0`. Confirm that `.gitignore` ignores `target/`.
2. Run `cargo build` in the mount, cold. Record the wall time.
3. Count `WorkspaceDirty` messages and snapshot requests during the build. Both must be zero.
4. After the build, `jj status` shows no changed and no untracked path.
5. Run `jj new` to another commit and back. `target/` survives with the same size, content and modes, and its files with the same times (an overlay directory does not keep its own).
6. Restart jjfsd. `target/` is intact, `lost-` does not grow, and a second `cargo build` rebuilds no local crate.
7. Run the collision scenario above as an integration test: same kind shows the local bytes as a modification; another kind sets them aside in `lost-`.
8. Repeat in a stock checkout and compute the ratio of the medians. Record which I/O path the run measured.
9. Run the crash case for a tracked file. It fails until the write-ahead log lands.
10. Run the reported-path case: write `foo`, snapshot, break the `Control` stream before or after jjfsd applies the checkout, add `foo` to `.gitignore`, reattach, run `jj status`. `foo` stays tracked with its content.
11. Run the passthrough cases: without the capability the mount serves on the standard path; a writable open of a tracked file never uses passthrough. A privileged run, with real registration and mmap writes, is still to do on the demo VM.

### Measurement plan

PROPOSED: measure the standard path first, then passthrough on a mount that holds the privilege. A baseline run with no classification separates the FUSE cost from the classification cost. If a ratio exceeds its gate, profile the create path first: the matcher call, the cache lookup and the index append.

## Known limits

* **Visiting a commit without the ignore rule:** check out an older commit whose `.gitignore` lacks the `target/` rule, and the next snapshot records and uploads all of `target/`; returning to the first commit then deletes the files, now tracked. Stock jj keeps files over `snapshot.max-new-file-size` untracked, so large outputs are neither stored nor deleted there. This follows from deferring the size check, and holds until the untracked class lands.
* **Nested repositories:** stock jj never snapshots a directory that holds a `.git` or `.jj` entry (upstream issue 4349). jjfsd does not treat such a directory specially: it is tracked or ignored by the normal rules, so a clone made inside the mount is snapshotted. A follow-up issue exists.
* **A build uploaded, then deleted:** check out a commit whose `.gitignore` lacks the `target/` rule, take a snapshot, and return: the snapshot reports `target/app` (a 3 MiB file in the reproduction), and after returning the file is gone. Stock jj leaves it untracked because of `snapshot.max-new-file-size`. This follows from deferring the size check.
* **Local bytes versus the committed version:** when a checkout tracks the path of an ignored file, the local bytes show and the next snapshot uploads them as a modification; the committed version does not show. OPEN, see [Checkout collision](#checkout-collision).
* **Renamed before its checkout:** a file that stops being ignored and is renamed before its checkout comes back under its promoted name after a crash restart; its latest bytes are kept.
* **Recreating a reported path:** create-time classification asks the base tree and the set of files a snapshot reported whose checkout has not arrived (`was_reported_as_file`), so a file deleted and recreated at a reported path stays tracked. The set holds files only: a file created below a directory that a snapshot reported is classified by the base tree and the rules alone.
* **Deleting on a full disk:** a data file is removed only after its removal line reaches the index. Removal lines may use a 64 KiB reserve and a compaction settles the waiting deletes, so deleting frees space; creating on a full disk fails with `ENOSPC`. The reserve is used once: it is filled again only at the next compaction or start, so a second removal burst on a still full disk waits for a snapshot.
* **Special files:** a FIFO, socket or device node cannot be created anywhere in the mount, also below an ignored directory (`EPERM`, as jj trees hold only files, symlinks and directories). Stock jj lets a build make them in `target/`.
* **`lost-` has no cleanup:** nothing removes it until the overlay command exists, so it grows with every file that is set aside. A file promoted and retired is set aside only when it was lent to the kernel (see [FUSE passthrough](#fuse-passthrough)).
* **Write through a name just after a split:** a handle opened before a snapshot splits a linked name off is covered under Hard links. A path-based open between the snapshot's unlock and the delivery of the invalidation also reaches the shared inode, and its write goes to the names that stay ignored.
* **Shared mappings on a read-only mount:** a store into a writable shared mapping made before the read-only switch is accepted by the kernel's page cache without asking jjfsd, and fails with `EROFS` when the kernel writes it back, so only a process that calls `msync` or `fsync` learns of it. The statement "every change fails with `EROFS`" holds for requests jjfsd receives.
* **Handed-over files on a read-only mount:** a file handed to the kernel before the read-only switch stays writable by the kernel, which bypasses jjfsd, until it is closed (see [FUSE passthrough](#fuse-passthrough)).
* **Digest under the store lock:** digesting a large handed-over file, during a promotion or a snapshot, happens under the store lock, so other operations wait meanwhile.
* **Untracking many files:** `jj file untrack` in a VFS workspace holds the store lock for the whole copy of the kept files into the overlay, so other operations wait. 5,000 files took about 23 s in a debug build (measured on a busy machine). The jj-daemon checkout timeout is 120 s, so a very large directory could reach it.
* **Mapped store after the last close:** a store through a memory mapping of a handed-over file after its last close sends jjfsd no change signal. It is found by content at the next check, not announced.
* **jj-lib upgrade:** an exact version match is required at attach, and the two are upgraded and restarted together. After an upgrade of jj-daemon alone, a mount with no unsnapshotted write exits, and one with unsnapshotted writes turns read-only until jjfsd is upgraded too. A jjfsd restart before a matching jj-daemon has taken the snapshot moves unsnapshotted tracked writes to `lost-`. Snapshot before upgrading, then upgrade both.
* **Hard links:** a handle opened on a linked file before a rule change splits one name off keeps writing to the names that stay ignored, not the visible copy. A hard link never spans a tracked path. Linked symlinks come back after a restart as separate symlinks with the same target.
* **A failed `link`, `mkdir` or `symlink` whose undo fails:** these write their index line before the name is made. If the operation then fails, an `rm` line takes the line back. If that `rm` line cannot be written either (the disk stays full until a restart), the `rm` line stays queued and is retried, and a restart brings back the entry whose operation failed: an extra visible name of the file, or an empty directory or a symlink. No bytes are lost. A failed create of a file loads as absent, because its data file is missing.
* **Overlay directory times:** an overlay (ignored) directory is not a tree directory, so it keeps no time across a restart and shows the default of the directory that restores it. A build that watches such a directory (a `rerun-if-changed` on `target/`) sees a new time after a restart. Tracked directories keep theirs.
* **Clean file times:** a checkout that changes many stat'ed files costs about twice as long (17 ms instead of 9 ms for 5,000 files). A power loss, or a jjfsd crash inside an unsynced batch of tombstones, can bring back an older time for those paths, which costs a missed rebuild check, never data.
* **Write-ahead log:** not built, see above.

## Risks

* **FUSE I/O during a build:** each small read, write and lookup crosses the FUSE boundary. #143 adds readdirplus, parallel directory operations and a deeper background queue; the baseline measurement quantifies the rest.
* **Passthrough needs a privilege:** most mounts meet the 1.2 times gate on the standard path.
* **Rule drift between jjfsd and jj-daemon:** both link jj-lib, and attach fails on a version mismatch.
* **Full disk reaches more than the overlay:** with no quota, a build that fills the disk can also stop the jj store and snapshot staging.
* **Reclassification stalls a snapshot:** a rule change re-evaluates every overlay entry once, which costs time on a large `target/`.
* **Restart cost:** the first snapshot after a restart hydrates every directory that holds a pending entry.

## Implementation plan

| Step | Status |
| --- | --- |
| Move to jj-lib 0.48.0 | Done on main |
| Reserve the overlay directory across restarts | #142, merged |
| Matcher that mirrors stock chaining | #145 |
| Classify at create, data files and index, rule changes, reported-path set, checkout collisions, restart, renames, `remove_child_to_move`, `gone` | #150 |
| FUSE options: readdirplus, parallel directory operations, background queue, writeback as an option | #143 |
| Passthrough in the core: `supports_passthrough`, `backing_file`, fallback | #144 |
| Passthrough for overlay files, held files, writes after release | #152 |
| `Settings` at attach, mount after attach | #149, fork #99 |
| Excludes check before every snapshot, applied as base rules, re-evaluation | #151, fork #100 |
| Untrack check and keep list, times of a kept file unchanged | #153, fork #101 |
| Clean file times across restart | #154 |
| Hard links between ignored files | #155 |
| Baseline, classification and final measurements | To do, on the demo VM, after #150 and #152 land |
| Untracked class and size check | Deferred |
| Overlay list and delete commands | Deferred |
| Write-ahead log | Stretch, not built |

**Merge order.** The overlay pull requests of jj-vfs are one linear stack, each based on the one before, merged from the bottom: main, then #149 (settings), #150 (classify and overlay), #151 (excludes), #153 (untrack), #154 (clean file times), #155 (hard links) and #152 (passthrough for overlay files, which also has the core passthrough branch as a second parent). The fork stack is #99 (settings), #100 (excludes) and #101 (untrack), in that order, each on the one before.

**Conformance pins.** `ci/jj-fork-rev` names the fork commit the conformance job runs against. Each pull request that needs a daemon change pins the fork pull request that matches it: #149 pins the head of fork #99, #151 the head of fork #100, and #153 the tip of the fork's pin branch, which merges fork #101's head with the previous tip so that it only moves forward. The file's header comment says which fork pull request it pins. Before a jj-vfs pull request merges, its pin moves to the commit that landed in the fork's main.

## Open items

* **Checkout collision rule:** OPEN, see [Checkout collision](#checkout-collision). Built as stock jj; review asked for a product decision.
* **Passthrough default:** built on by default with no jjfsd switch. OPEN, raised in review: make it opt-in instead.
* **Settings timeout:** 3 seconds, fixed. OPEN: make it configurable, since a loaded machine could otherwise fail to mount.
* **jj-lib version check:** OPEN: an upgrade procedure, or a matcher version that changes only when the matching rules do.
* **Overlay list and delete relay:** keep the relay through jj-daemon until the CLI has a reason to reach jjfsd directly.
* **Resolved:** kernel cache settings (#143 serves readdirplus; the one-hour timeouts are on main), `mmap` on ignored files (the standard path serves mappings through the kernel page cache, with no `direct_io`; with passthrough, #152 covers writes through a mapping after release), the reported-path set (built with generation tags), the kernel invalidation rule (built in #150 and #155), the index format version (built), and deleting on a full disk (reserve and settle after compaction, built).

## Decision record

Agreed:

* **Architecture:** jjfsd evaluates ignore rules itself, with jj's matcher linked as a library. No RPC on the create path.
* **Classification:** at create time, before the entry enters the dirty set. Overlay entries never enter it, never send `WorkspaceDirty`, and never reach a snapshot.
* **Ignore rule source:** as stock jj: tracked from the working-copy commit's tree, ignored from the excludes (lowest precedence) and the `.gitignore` files on disk. Not from the commit.
* **Promotion:** a file that stops being ignored and is not tracked becomes an ordinary untracked file, always snapshotted until the untracked class lands.
* **Disk full:** no overlay quota; `ENOSPC` to the process.
* **Performance gates:** 1.2 times on the standard path, 1.05 times with passthrough.
* **Meaning of "lose a write":** a process crash only.
* **Write-ahead log:** a stretch goal, not a priority.
* **Untrack:** keeps the file as an overlay entry, after a check that the paths are ignored; only untrack keeps a file, through the keep list on its checkout.
* **Excludes:** checked before every snapshot; `Settings` resent when any setting changes.
* **Attach and startup:** settings are the reply to the attach; jjfsd mounts nothing until they arrive.
* **Passthrough:** on by default for overlay files only, with a fallback on `EPERM`. Writeback cache off by default.
* **Instance id:** the write-ahead log must keep it with the logged writes.
* **Kernel invalidation:** every step that changes what a name refers to invalidates that entry; built.
* **Core contract additions:** the hooks in [Core contract additions](#core-contract-additions).
* **Deferred:** the untracked class with the size check, and the overlay commands.

Proposed: the untracked-paths message, the overlay command requests and the instance id in the log.

Open: listed in [Open items](#open-items).
