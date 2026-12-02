# jj-vfs

jj-vfs mounts a [jj](https://github.com/jj-vcs/jj) (Jujutsu) repository as a virtual filesystem without cloning or writing the full working tree to disk upfront. Compilers, editors, build systems, and coding agents access files through standard OS paths served by [jjfsd](src/main.rs). Directories and file contents hydrate on demand from a local repository or from [jj-commit-cloud](https://github.com/jj-vcs/jj-commit-cloud).

Unmodified tools read and edit a mounted workspace like any local directory, and jj commands operate on the same checkout without scanning untouched subtrees. jj-vfs separates its filesystem core in [src/core_vfs/mod.rs](src/core_vfs/mod.rs) from VCS metadata and storage backends. One daemon can host concurrent workspaces over local repositories or a shared Commit Cloud service. On `main` today, jjfsd mounts local jj workspaces read-only over Linux FUSE. Writable overlays, Commit Cloud integration, and cross-platform transports remain in progress; see [Project Status](#project-status).

<!--
Diagram styling and update instructions:
- Mermaid flowchart with rounded nodes and the jj documentation palette: indigo #4051B5 borders and emphasis fill, navy #0E254F text, lavender #EDF2FA and #F7F9FC panels, and #4C7BD9 arrows that read on light and dark pages. No green, yellow, or red. Shape and line style carry the meaning: cylinders are storage, the filled box is jjfsd, dashed outlines are companion jj-commit-cloud components, and dotted arrows are the optional cached path.
- To update: edit the node or edge declarations below and preview the rendered Mermaid block in Markdown.
-->
```mermaid
%%{init: {"theme": "base", "themeVariables": {"fontSize": "13px", "lineColor": "#4C7BD9", "primaryColor": "#FFFFFF", "primaryBorderColor": "#4051B5", "primaryTextColor": "#0E254F", "clusterBkg": "#F7F9FC", "clusterBorder": "#C5D2E4", "titleColor": "#0E254F", "edgeLabelBackground": "#FFFFFF"}, "flowchart": {"nodeSpacing": 22, "rankSpacing": 40, "padding": 10}}}%%
flowchart LR
    classDef client fill:#FFFFFF,stroke:#4051B5,stroke-width:1.5px,color:#0E254F,rx:10,ry:10;
    classDef companion fill:#FFFFFF,stroke:#4051B5,stroke-width:1.5px,stroke-dasharray:5 4,color:#0E254F,rx:10,ry:10;
    classDef daemon fill:#4051B5,stroke:#0E254F,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef store fill:#EDF2FA,stroke:#0E254F,stroke-width:1.5px,color:#0E254F;

    subgraph Machine["Each workstation, VM, or agent sandbox"]
        Tools("Editors, builds,<br/>and coding agents"):::client
        Cli("jj client"):::client
        Transport("OS VFS transport<br/>Linux FUSE"):::client
        Vfs("jjfsd<br/>VFS daemon"):::daemon
        LocalState[("Local cache and<br/>writable overlay")]:::store
        CcDaemon("jj-cc-daemon<br/>optional local cache"):::companion
    end

    subgraph Storage["Backing storage"]
        LocalRepo[("Local repository<br/>jj or Git store")]:::store
        CcServer("jj-cc-server<br/>Commit Cloud"):::companion
    end

    Tools --> Transport
    Cli --> Transport
    Transport --> Vfs
    Vfs --> LocalState
    Vfs --> LocalRepo
    Vfs --> CcServer
    Vfs -.-> CcDaemon
    CcDaemon -.-> CcServer

    style Machine rx:12,ry:12
    style Storage rx:12,ry:12

    linkStyle default stroke-width:1.5px
```

Target jj-vfs architecture. Solid arrows show direct filesystem and storage calls, and dotted arrows show the optional path through the Commit Cloud local cache. Cylinders represent local storage, the filled box is jjfsd, and dashed outlines mark companion jj-commit-cloud components.

## Project Status

jj-vfs started as a proof-of-concept and is under active development. APIs, CLI flags, mount layouts, and performance characteristics still change without stability guarantees. Use jj-vfs to evaluate and experiment, and keep important work in another repository as well.

The repository separates implemented prototype features from planned work:

* **Implemented on `main`:** [jjfsd](src/main.rs) runs as a read-only Linux FUSE prototype via `jjfsd <MOUNTPOINT> <WORKSPACE_ROOT>`, backed by `jj_lib`, exposing `commits/<commit_id>/` and `workspaces/<workspace_name>/` trees. The transport-agnostic core in [src/core_vfs/mod.rs](src/core_vfs/mod.rs) provides initial pure-Rust types along with the `FileBackend` and `SymlinkBackend` traits.
* **In progress and planned:** Writable workspaces with a local crash-safe overlay, deadlock-free multi-inode locking, and `FUSE_PASSTHROUGH` I/O; Commit Cloud and local Git storage backends with shared caching tiers; background snapshot sync; ranged file reads and partial directory reads; and macOS and Windows transports.

## Why VFS

Materialized checkouts write a full copy of tracked files onto local disk for every workspace. That model fits a single repository on one laptop, yet runs into four bottlenecks as repositories grow and as developers, build farms, and coding agents work in parallel:

* **Duplicated Working Trees:** Spawning parallel workspaces or short-lived agent sandboxes copies tracked files once per checkout. Each extra copy multiplies disk usage, network transfer, and OS page-cache footprint before any tool reads a file.
* **Full-Tree Snapshot Scans:** Discovering local edits on a materialized filesystem requires walking the directory tree or maintaining a separate file-watcher daemon. Status and snapshot latency scale with total repository size, not the edited working set.
* **Checkout and Rebase Disk Churn:** Switching commits or rebasing a stack rewrites every differing file on disk before returning control. Materializing merge conflicts writes conflict marker files into the working tree.
* **Slow Startup on Large Trees and Binaries:** Repositories with large directories, deep histories, or multi-gigabyte binary assets require long upfront downloads even when a build, editor, or agent reads a small set of files or byte ranges.

jj-vfs keeps startup time, metadata operations, and local disk usage proportional to the active working set. It hydrates trees and files on demand, shares one read-only cache across workspaces on a host, and records edits in a thin local overlay.

## How jj-vfs Works

### Projects, Repositories, and Workspaces

When paired with [jj-commit-cloud](https://github.com/jj-vcs/jj-commit-cloud), jj-vfs fits into a three-level model that separates shared codebase history from each developer's or agent's active state:

* **Projects:** A project owns one isolated pool of immutable commits, directory trees, symlinks, and file blobs for a codebase. Unrelated codebases live in separate projects with disjoint histories.
* **Repositories:** A repository belongs to a project and owns an independent operation log, operation heads, bookmarks, and working-copy pointers (`@`). Parallel writers append operations without repository locks, and jj-cc-server merges concurrent heads using jj's 3-way view merge and stored conflicts (`Merge<TreeId>`).
* **Workspaces:** A workspace attaches to a repository and is the unit checked out into jj-vfs. Mounting a workspace projects its checked-out commit tree through a local directory on demand, pairing immutable repository objects with a per-workspace writable overlay. One host can mount multiple isolated workspaces over a shared read-only cache, and one repository can attach workspaces across separate hosts.

In local mode, jjfsd mounts workspaces from a local jj repository without a remote server. See the [jj-commit-cloud README](https://github.com/jj-vcs/jj-commit-cloud/blob/main/README.md) for server storage options, deployment topologies, and Git import and export workflows.

<!--
Diagram styling and update instructions:
- Mermaid flowchart with rounded nodes and the jj documentation palette: indigo #4051B5 borders and emphasis fill, navy #0E254F text, lavender #EDF2FA and #F7F9FC panels, and #4C7BD9 arrows that read on light and dark pages. No green, yellow, or red. The filled box is the shared project, tinted boxes are repositories, white boxes are workspaces checked out into jj-vfs, the cylinder is the host-wide read-only cache, and dotted arrows show shared cache reads.
- To update: edit the node or edge declarations below and preview the rendered Mermaid block in Markdown.
-->
```mermaid
%%{init: {"theme": "base", "themeVariables": {"fontSize": "13px", "lineColor": "#4C7BD9", "primaryColor": "#FFFFFF", "primaryBorderColor": "#4051B5", "primaryTextColor": "#0E254F", "clusterBkg": "#F7F9FC", "clusterBorder": "#C5D2E4", "titleColor": "#0E254F", "edgeLabelBackground": "#FFFFFF"}, "flowchart": {"nodeSpacing": 22, "rankSpacing": 40, "padding": 10}}}%%
flowchart TD
    classDef project fill:#4051B5,stroke:#0E254F,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef repo fill:#EDF2FA,stroke:#4051B5,stroke-width:1.5px,color:#0E254F,rx:10,ry:10;
    classDef ws fill:#FFFFFF,stroke:#4051B5,stroke-width:1.5px,color:#0E254F,rx:10,ry:10;
    classDef store fill:#EDF2FA,stroke:#0E254F,stroke-width:1.5px,color:#0E254F;

    subgraph Cloud["Commit Cloud service"]
        Project("Project<br/>shared commits, trees, and blobs"):::project
        RepoA("Repository<br/>Alice's op log and bookmarks"):::repo
        RepoB("Repository<br/>agent's op log and bookmarks"):::repo
    end

    subgraph Host["Host running jjfsd"]
        Ws1("Workspace checkout<br/>virtual tree and local overlay"):::ws
        Ws2("Workspace checkout<br/>virtual tree and local overlay"):::ws
        Cache[("Shared read-only cache<br/>clean trees and blobs")]:::store
    end

    Project --> RepoA
    Project --> RepoB
    RepoA --> Ws1
    RepoB --> Ws2
    Ws1 -.-> Cache
    Ws2 -.-> Cache

    style Cloud rx:12,ry:12
    style Host rx:12,ry:12

    linkStyle default stroke-width:1.5px
```

Target multi-workspace layout. One project stores a codebase's history once, each developer or agent owns a repository on top of it, and each workspace checks out into jj-vfs with its own local overlay while sharing clean trees and blobs from one host cache.

### Read-Only Hydration, Local Overlays, and Caching

The planned storage architecture splits read and write paths behind separate, pluggable boundaries and layers caching across both paths:

* **On-Demand Read Path:** Directory trees, file attributes, and file contents load only when accessed. Metadata operations (`lookup`, `stat`, and `readdir`) resolve without downloading file bytes. The target read boundary supports single-entry lookups, paginated directory reads for large directories, and byte-range reads for large files.
* **Per-Workspace Local Overlay:** Uncommitted edits, deletions, and ignored build outputs stay in a thin local disk overlay for each workspace. Keeping writes local keeps network roundtrips and retries out of kernel write handlers and preserves uncommitted state across daemon restarts.
* **Zero-Walk Snapshots and Background Sync:** Because jjfsd records every mutation passing through the overlay, working-copy snapshots inspect only modified paths instead of walking the full tree. With Commit Cloud, background uploads can store modified blobs in the shared content-addressed store so snapshots promote metadata references and another host can resume the same workspace.
* **Layered Caching and Targeted Invalidation:** Warm reads use OS kernel page and attribute caches - plus `FUSE_PASSTHROUGH` where supported - backed by a shared per-host disk cache and optional cluster or CDN caches. Switching commits diffs the old and new trees and invalidates only changed kernel cache entries.

### Architectural Principles

The planned design follows five vendor-neutral principles:

* **VCS-Agnostic Core:** The core VFS owns filesystem semantics, caching, and local mutable state. Commit graphs, repository layouts, and conflict logic stay in the VCS layer.
* **Faithful POSIX Semantics:** Unmodified compilers, linkers, IDEs, and build tools rely on POSIX behavior. The core targets hardlinks and link counts, open files surviving `unlink` and ancestor `rename`, atomic inode-preserving renames, stable per-mount inode numbers, and monotonic nanosecond `mtime` and `ctime` semantics. Where POSIX leaves behavior unspecified, the core matches native filesystems such as ext4.
* **Well-Defined API Boundaries:** Three contracts stay separate - an external API for build systems, IDEs, and CLIs covering discovery, change cursors, write barriers, and bulk metadata queries; an internal storage API using opaque content IDs; and an OS kernel transport boundary supporting caching and passthrough I/O.
* **Cross-Platform Portability:** OS-specific kernel transports sit behind the pure-Rust core in [src/core_vfs/mod.rs](src/core_vfs/mod.rs), starting with Linux FUSE (`fuser`) and targeting macOS and Windows.
* **Security and Multi-Tenant Isolation:** Workspace and project access boundaries stay enforced per caller identity, preventing data leaks across repositories or concurrent agent sandboxes.

## Documentation

Additional VFS documentation - a quickstart guide, system design, backend and tool API specifications, and architectural principles - is a work in progress.

Design and internals live alongside the core crate:

* **[Core VFS Overview](src/core_vfs/README.md):** Target layering and trait boundaries for the transport-agnostic core VFS, including node backends, inode locking, logical file handles, and known gaps.

Project and contributor guides live in `docs/` and the repository root:

* **[Contributing](docs/contributing.md):** Contribution workflow, code review process, and Contributor License Agreement (CLA) requirements.
* **[Code of Conduct](docs/code-of-conduct.md):** Contributor Covenant 3.0 community guidelines.
* **[Agent Instructions](AGENTS.md):** Coding-agent conventions, module invariant headers, and jj commit hygiene.
* **[Documentation and RFC Instructions](docs/AGENTS.md):** Style, structure, linking, and Mermaid diagram conventions for repository docs.

For server setup, deployment guides, and the full Commit Cloud data model, see the [jj-commit-cloud documentation](https://github.com/jj-vcs/jj-commit-cloud#documentation).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

### Source Code Headers

Every source file must include the Apache 2.0 copyright and license header. The [.github/workflows/license-headers.yml](.github/workflows/license-headers.yml) workflow checks this header on changed `.rs`, `.proto`, and `.sql` files:

```text
Copyright 2026 Google LLC

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```
