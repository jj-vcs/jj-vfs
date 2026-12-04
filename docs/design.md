# JJ VFS Design

## Summary

[jj-vfs](../README.md) mounts a [jj](https://github.com/jj-vcs/jj) repository as an on-demand virtual filesystem (VFS) served by [jjfsd](../src/main.rs) without writing the full tree to disk. The target architecture splits OS filesystem state in jjfsd from VCS logic and caching in jj-daemon, backed by a local repository or [jj-server](https://github.com/jj-vcs/jj-server), with a thin jj CLI calling jj-daemon. Today, `main` holds a read-only Linux FUSE prototype and transport-agnostic traits in [src/core_vfs/mod.rs](../src/core_vfs/mod.rs); writable overlays, the daemon split, and non-Linux transports remain planned.

## Terminology

The jjfsd ↔ jj-daemon interface exchanges five core types:

* `repo_path`: Workspace-relative entry path, distinct from any local cache path.
* `TreeId`: Opaque identifier for a directory tree.
* `FileId`: Opaque identifier for a file blob, chunk, or chunk manifest.
* `SymlinkId`: Opaque identifier for a symbolic link target.
* `VfsDirtyEntry`: Structured record of one uncommitted change - a file update, symlink, mode change, or deletion.

## Key Design Decisions

Building on the [architectural principles](../README.md#architectural-principles) and [motivation](../README.md#why-vfs) in [README.md](../README.md), five decisions shape the boundary across jjfsd, jj-daemon, and the jj CLI:

* **Strict VFS and VCS Separation:** jjfsd has zero dependency on VCS traits from `jj_lib` (such as `Repo`, `OpStore`, `OpHeadsStore`, and `IndexStore`) or its conflict-aware tree type (`MergedTree`). Its internal API with jj-daemon exchanges only `TreeId`, `FileId`, `SymlinkId`, and `VfsDirtyEntry`, keeping jjfsd reusable across VCS backends. When virtual paths expose commit trees, jj-daemon resolves commit IDs to `TreeId`s; passing read-only commit IDs across the boundary remains under consideration.
* **Thin jj CLI:** The target jj CLI is a standalone binary with zero `jj_lib` or VFS logic, delegating execution to jj-daemon. Centralizing execution in jj-daemon keeps one coordinator for repository and jjfsd state, avoids cold-starting `jj_lib` on short-lived invocations, and reuses warm caches and jj-server connections. Standard upstream jj serves legacy daemon-free workflows; a dual-mode CLI remains an option if helpful for packaging or migration.
* **Opaque, Immutable Identifiers:** Object identifiers follow two guarantees, with `repo_path` passed alongside lookups to support path-dependent backends, directory-level access control, and audit logging:
  * **Immutability:** A `FileId` maps to one fixed byte sequence, a `SymlinkId` maps to one fixed link target, and a `(repo_path, TreeId)` pair maps to one fixed set of directory entries. Backends never modify the target of an existing identifier in place, so jjfsd caches them without revalidation.
  * **Identity:** Identifiers are opaque byte strings that jjfsd never parses or constructs. Equality is one-way sound: `id1 == id2` guarantees identical descendant subtrees for `TreeId` and identical content for `FileId` or `SymlinkId`, while distinct identifiers may still refer to identical content. The empty tree identifier `empty_tree_id()` is identical at every `repo_path`.
* **VFS-Owned Chunking and Backend-Minted Identifiers:** Chunking policy lives in jjfsd because the VFS observes file sizes, read offsets, and dirty byte ranges at the mount boundary. Keeping chunking out of jj-daemon and jj-server lets VFS implementations adapt splitting strategies for partial reads and writes without coupling storage backends to a chunking algorithm. Backends mint every `FileId` and `TreeId` because each backend owns its canonical hashing, serialization, and integrity checks. This keeps jjfsd independent of hash formats and lets storage evolve internal digests without changing the VFS.
* **Baseline IPC Streaming With Deferred Zero-Copy Cache:** The baseline jjfsd ↔ jj-daemon API streams file bytes over IPC so the contract stays independent of host filesystem features. Sharing a local cache directory via pinned immutable paths or copy-on-write reflinks remains a deferred optimization outside the baseline API.

## Design

### System Overview

Three interface layers separate callers, the local daemons, and backing storage.

<!--
Diagram styling and update instructions:
- Mermaid flowchart TB with rounded nodes, curvy basis arrows, Light/Dark-adaptive translucent fills (omitting theme override so text follows the page theme), and the jj palette: solid indigo (#4051B5 / #6C7EE1, white text) for jj-vfs, subtle blue (#4C7BD908 / #4C7BD9) for callers, dashed sky blue (#2F9FDF24 / #2F9FDF) for API boundaries, medium blue (#4C7BD91E / #4C7BD9) for jj-daemon and local repository cylinder, dashed subtle blue (#4C7BD908 / #4C7BD9) for companion jj-server, dashed airy blue panels (#4C7BD908 / #4C7BD955) for grouped External API and optional single-process daemon containers, and #4C7BD9 arrows. No green, yellow, or red.
- To update: edit the node or edge declarations below, keep labels wrapped with <br/> so width stays under 850px, and preview in Markdown.
-->
```mermaid
%%{init: {"themeVariables": {"fontSize": "12px"}, "flowchart": {"curve": "basis", "nodeSpacing": 22, "rankSpacing": 28, "padding": 12, "subGraphTitleMargin": {"top": 6, "bottom": 12}}}}%%
flowchart TB
    classDef client fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef api fill:#2F9FDF24,stroke:#2F9FDF,stroke-width:1.5px,stroke-dasharray:5 4,rx:10,ry:10;
    classDef daemon fill:#4051B5,stroke:#6C7EE1,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef medium fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef companion fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,stroke-dasharray:5 4,rx:10,ry:10;
    classDef store fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px;

    OsApps("OS Kernel & Apps<br/>POSIX file I/O (open, read)<br/>Compilers, editors, ls"):::client
    DevTools("VFS-Aware Dev Tools<br/>Build tools, IDEs, file watchers<br/>Bulk hashes, globs, cursors"):::client
    Cli("jj CLI<br/>Thin client<br/>jj new, status, edit"):::client

    KernelApi("Kernel API<br/>FUSE<br/>VCS-agnostic OS mount"):::api

    subgraph ExternalApi["External API"]
        ExtVfsApi("VFS API<br/>gRPC / JSON-RPC<br/>TBD API"):::api
        ExtVcsApi("VCS API<br/>jj CLI ↔ jj-daemon<br/>Outside core VFS contract"):::api
    end

    subgraph DaemonGroup["May link into single daemon"]
        Vfs("jj-vfs<br/>No VCS knowledge<br/>vfs_core, chunking, caching"):::daemon
        InternalApi("Internal API (VCS-agnostic)<br/>VFS: checkout, snapshot<br/>VCS: read_tree, stat_file,<br/>read_file, write_file, ..."):::api
        JjDaemon("jj-daemon<br/>jj_lib, VFS Working Copy<br/>JJ Server Backend or local Git/jj"):::medium
        Vfs <--> InternalApi
        InternalApi <--> JjDaemon
    end

    Server("jj-server<br/>Remote service<br/>Commits, trees, blobs, op-log"):::companion
    LocalRepo[("Local repository<br/>Git or jj store")]:::store

    OsApps <--> KernelApi
    KernelApi <--> Vfs
    DevTools <-.-> ExtVfsApi
    ExtVfsApi <-.-> Vfs
    Cli <--> ExtVcsApi
    ExtVcsApi <--> JjDaemon
    JjDaemon <-->|"HTTPS / gRPC"| Server
    JjDaemon <--> LocalRepo

    style ExternalApi fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,stroke-dasharray:5 4,rx:12,ry:12
    style DaemonGroup fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,stroke-dasharray:5 4,rx:12,ry:12

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```

Target high-level architecture. Solid arrows mark primary paths, and dotted arrows mark the optional external VFS API. The filled box is jj-vfs (the jjfsd binary), the cylinder is local repository storage, and dashed outlines mark API boundaries and the companion jj-server service. jj-daemon uses either jj-server or a local Git or jj repository; dashed containers group the VFS and VCS parts of the External API and show that jj-vfs and jj-daemon may link into a single process.

### Life of a Command

Tracing `jj edit <rev>` in a mounted workspace shows how the three API layers cooperate with jj-server; a local Git or jj repository replaces the jj-server calls with local store I/O.

<!--
Diagram styling and update instructions:
- Mermaid flowchart LR with rounded nodes, curvy basis arrows, Light/Dark-adaptive translucent fills (omitting theme override so text follows the page theme), and the jj palette: subtle blue (#4C7BD908 / #4C7BD9) for OS Kernel and jj CLI, dashed sky blue (#2F9FDF24 / #2F9FDF) for Kernel, Internal, and External API boxes, medium blue (#4C7BD91E / #4C7BD9) for internal component summaries, indigo-tinted container (#4051B51A / #4051B5) for jj-vfs, airy blue container (#4C7BD908 / #4C7BD955) for jj-daemon, dashed subtle blue (#4C7BD908 / #4C7BD9) for companion jj-server, and #4C7BD9 arrows. No green, yellow, or red.
- To update: edit the node or edge declarations below, keep labels wrapped with <br/> so width stays under 850px, and preview in Markdown.
-->
```mermaid
%%{init: {"themeVariables": {"fontSize": "11px"}, "flowchart": {"curve": "basis", "nodeSpacing": 14, "rankSpacing": 28, "padding": 10, "subGraphTitleMargin": {"top": 6, "bottom": 10}}}}%%
flowchart LR
    classDef client fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef api fill:#2F9FDF24,stroke:#2F9FDF,stroke-width:1.5px,stroke-dasharray:5 4,rx:10,ry:10;
    classDef inner fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef companion fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,stroke-dasharray:5 4,rx:10,ry:10;

    Kernel("OS Kernel (FUSE)<br/>Dentry and page cache<br/>FUSE_PASSTHROUGH<br/>App and agent syscalls"):::client
    Cli("jj CLI<br/>Thin client<br/>Parses flags, renders output<br/>No jj_lib or VFS logic"):::client

    subgraph Vfs["jj-vfs (VFS + chunking)"]
        VfsKernelApi("Kernel API<br/>lookup, getattr, readdir<br/>open, read(off, len), write<br/>FUSE_PASSTHROUGH"):::api
        VfsInternalApi("Internal API<br/>snapshot(ws) → dirty entries<br/>checkout(ws, tree_id)"):::api
        VfsInternals("Internals (no jj_lib)<br/>Writable overlay, chunking<br/>Live inode table"):::inner
    end

    subgraph Daemon["jj-daemon (VCS + cache)"]
        DaemonInternalApi("Internal API<br/>read_tree, stat_file, read_file<br/>write_file, write_manifest"):::api
        DaemonInternals("Internals<br/>jj_lib, VFS Working Copy<br/>JJ Server Backend, local cache<br/>Conflict flattening"):::inner
        DaemonExternalApi("External API<br/>edit(ws, rev), new, commit<br/>status, diff, resolve, log"):::api
    end

    Server("jj-server<br/>Objects: ReadTree, StatFile,<br/>Read/WriteFile, WriteManifest<br/>Commits: Read/WriteCommit,<br/>WriteTree<br/>State: OpStore, OpHeadsStore,<br/>IndexStore"):::companion

    Kernel -->|"6a. FUSE ops"| VfsKernelApi
    VfsKernelApi -.->|"4b. inval_entry<br/>inval_inode"| Kernel
    VfsInternalApi -->|"2b. write_file / manifest<br/>6b. read_tree / stat / read"| DaemonInternalApi
    DaemonInternalApi -->|"2a. snapshot<br/>4a. checkout"| VfsInternalApi
    Cli -->|"1. edit(ws, rev)"| DaemonExternalApi
    DaemonInternalApi -->|"2c. WriteFile / Manifest<br/>6c. Read (miss)"| Server
    DaemonInternals -->|"3. Tree / Commit<br/>5. Write Op / Head"| Server

    style Vfs fill:#4051B51A,stroke:#4051B5,stroke-width:2px,rx:12,ry:12
    style Daemon fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,rx:12,ry:12

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```

1. **Invoke Command (External API - VCS):** The thin jj CLI parses flags and calls `edit(workspace, rev)` on jj-daemon.
2. **Snapshot Dirty Edits (Internal API):** jj-daemon calls `snapshot(workspace)` on jj-vfs to collect uncommitted edits (2a). When the writable overlay is clean, jj-vfs returns an empty list with zero backend writes. When edits exist, jj-vfs flushes dirty files - chunking large files as needed - through `write_file` and `write_manifest` on jj-daemon (2b). jj-daemon forwards those writes to jj-server (2c) and returns backend-minted `FileId` values, and `snapshot` returns the changed `(repo_path, VfsDirtyEntry)` entries.
3. **Update Trees and Flatten Conflicts:** jj-daemon applies the dirty entries to the previous working-copy tree, writes updated ancestor trees and the snapshotted `@` commit to jj-server, and resolves `<rev>`. If `<rev>` holds unresolved conflicts, jj-daemon materializes the conflicted files into plain `FileId` values inside a synthetic `TreeId` so jj-vfs stays conflict-agnostic.
4. **Swap Root Tree and Invalidate Caches (Internal and Kernel APIs):** jj-daemon calls `checkout(workspace, tree_id)` on jj-vfs (4a). jj-vfs swaps the active root `TreeId` without downloading bytes, clears retired dirty entries, and emits `fuse_notify_inval_entry` and `fuse_notify_inval_inode` over the Kernel API for affected live inodes (4b).
5. **Publish Operation:** After `checkout` succeeds, jj-daemon writes the new operation and advances the active operation head in jj-server, then returns to the jj CLI to render output.
6. **Hydrate Reads on Demand (Kernel and Internal APIs):** Later, when a tool accesses a file, the OS kernel sends `lookup`, `getattr`, `readdir`, `open`, or `read` calls to jj-vfs (6a). On a miss, jj-vfs queries jj-daemon via `read_tree`, `stat_file`, and `read_file` (6b). jj-daemon serves warm hits from its local cache and fetches cold misses from jj-server (6c).

The optional VFS half of the External API stays idle during `jj edit`; VFS-aware tools call it outside CLI commands for bulk metadata, hash, or change-cursor queries.

## Trade-Offs and Alternatives

Each architectural choice trades operational or compatibility cost for decoupling and working-set scaling.

### Process Topology

* **Chosen:** Separate jj-vfs and jj-daemon processes communicating over IPC, with the option to link both into one binary.
* **Alternative:** A single monolithic daemon combining OS mounts and `jj_lib`.
* **Benefit:** Isolates crashes, restarts, and dependencies so other VCSs can plug into jj-vfs.
* **Cost:** Adds IPC serialization overhead and two daemon lifecycles to manage.

### CLI Packaging

* **Chosen:** Standalone thin jj CLI without `jj_lib`; standard upstream jj continues to serve daemon-free workflows.
* **Alternative:** A single dual-mode binary retaining `jj_lib` with daemon delegation.
* **Benefit:** Keeps one client execution path and avoids linking `jj_lib` into the thin binary.
* **Cost:** Requires distributing two binaries during migration (reversible if packaging needs warrant a dual-mode CLI).

### Large-File Hashing

* **Chosen:** Recursive `FileId` manifests owned by jj-vfs, keeping jj-daemon and jj-server chunk-agnostic.
* **Alternative:** Flat Git SHA-1 or SHA-256 blob hashes across the internal API.
* **Benefit:** Supports `O(log N)` partial reads and writes on large files without re-reading untouched ranges.
* **Cost:** Git export computes linear Git hashes on demand when 1:1 Git compatibility is needed.
* **Guardrails:** Backends accepting composite manifests enforce hash domain separation between leaves and manifests, a nesting-depth cap, and `total_size` equal to the sum of child byte lengths.

### Path-Scoped Lookups

* **Chosen:** Pass `repo_path` alongside `TreeId`, `FileId`, and `SymlinkId` lookups.
* **Alternative:** Pure content-addressed lookups keyed by object ID alone.
* **Benefit:** Supports directory-level access control, path-dependent backends, and audit logging.
* **Cost:** Adds one path field per request, and caches must treat `(repo_path, TreeId)` as the immutability unit (pure content-addressed backends ignore the path).

### Conflict Handling

* **Chosen:** Flatten unresolved conflicts in jj-daemon into a resolved synthetic `TreeId` at checkout.
* **Alternative:** Expose `MergedTree` conflicts to jj-vfs and render conflict markers in the mount.
* **Benefit:** Keeps jj-vfs free of VCS-specific conflict semantics and marker formatting.
* **Cost:** Requires extra synthetic tree and blob writes in jj-daemon when checking out conflicted commits.

### Bulk Byte Transport

* **Chosen:** Stream file and chunk bytes over baseline IPC.
* **Alternative:** Share a local cache directory passing pinned paths or copy-on-write reflinks, or pass file descriptors over raw Unix sockets (`SCM_RIGHTS`).
* **Benefit:** Works over standard gRPC and HTTP/2 and any host filesystem, avoiding cache-pinning and `FUSE_PASSTHROUGH` write races.
* **Cost:** Adds memory copies and IPC traffic on large reads and writes; tracked as a deferred optimization.

### Commit Awareness (Open)

* **Chosen:** Provisional `TreeId`-only boundary, with jj-daemon resolving commit IDs to `TreeId`s.
* **Alternative:** Expose read-only commit IDs across the internal jj-vfs ↔ jj-daemon API.
* **Benefit:** Keeps commit-graph concepts out of the VCS-agnostic VFS contract.
* **Cost:** Adds a resolution step for virtual commit views such as `commits/<commit_id>/`.
