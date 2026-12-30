# jj-vfs

jj-vfs mounts a [jj](https://github.com/jj-vcs/jj) repository as a virtual
filesystem (VFS) without cloning or writing the full working tree to disk
upfront. Compilers, editors, build systems, and coding agents can access files
through standard OS paths served by [jjfsd](crates/jjfsd/src/bin/jjfsd/main.rs). Directories and file
contents hydrate on demand from a local repository or from [jj-server](https://github.com/jj-vcs/jj-server).

Unmodified tools can use jj-vfs to read and edit a mounted workspace like any
local directory, and jj commands operate on the same checkout without scanning
untouched subtrees. jj-vfs separates its filesystem core in
[crates/core_vfs](crates/core_vfs/src/lib.rs) from VCS metadata and storage
backends. One daemon can host concurrent workspaces over local repositories or a
shared jj-server commit store.

In the current PoC state, jjfsd mounts a jj workspace that jj-daemon serves over
Linux FUSE, for reading and writing. jj-server integration and cross-platform
transports remain in progress; see [Project Status](#project-status).

<!--
Diagram styling and update instructions:
- Mermaid flowchart with rounded nodes, curvy basis arrows, translucent 8-digit hex fills that adapt to GitHub Light and Dark modes (omitting theme override so text follows the page theme), and a simplified blue-only jj palette: solid indigo (#4051B5 / #6C7EE1, white text) for jjfsd, subtle blue (#4C7BD908 / #4C7BD9) for clients, transports, and jj-daemon, dashed subtle blue (#4C7BD908) for companion jj-server, airy tinted blue panels (#4C7BD908 / #4C7BD955) for subgraphs, medium blue cylinders (#4C7BD91E / #4C7BD9) for local storage, and #4C7BD9 arrows. No green, yellow, or red.
- To update: edit the node or edge declarations below and preview the rendered Mermaid block in Markdown.
-->
```mermaid
%%{init: {"themeVariables": {"fontSize": "12px"}, "flowchart": {"curve": "basis", "nodeSpacing": 18, "rankSpacing": 26, "padding": 12, "subGraphTitleMargin": {"top": 6, "bottom": 14}}}}%%
flowchart LR
    classDef client fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef companion fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,stroke-dasharray:5 4,rx:10,ry:10;
    classDef daemon fill:#4051B5,stroke:#6C7EE1,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef store fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px;

    subgraph Machine["Each workstation, VM, or agent sandbox"]
        Tools("Editors, builds,<br/>and coding agents"):::client
        Transport("OS API (FUSE)<br/><small>VCS-agnostic OS mount</small>"):::client
        Vfs("jjfsd<br/>VFS daemon"):::daemon
        LocalState[("Local cache and<br/>writable overlay")]:::store
        Cli("jj CLI"):::client
        JjDaemon("jj-daemon"):::client
        LocalRepo[("Local repository<br/>jj or Git store")]:::store
    end

    subgraph Service["Remote commit store"]
        Server("jj-server"):::companion
    end

    Tools --> Transport
    Tools -.->|"jjfsd API"| Vfs
    Transport --> Vfs
    Vfs --> LocalState
    Vfs <--> JjDaemon
    Cli --> JjDaemon
    JjDaemon --> LocalRepo
    JjDaemon ---> Server

    style Machine fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,rx:12,ry:12
    style Service fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,rx:12,ry:12

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```

Target jj-vfs architecture. Solid arrows show required filesystem, daemon, and
storage calls, and the dotted arrow shows optional direct calls to the jjfsd
API. Cylinders represent local storage, the filled box is jjfsd, and the dashed
outline marks jj-server as a companion project.

## Project Status

jj-vfs started as a proof-of-concept and is under active development. APIs, CLI
flags, mount layouts, and performance characteristics still change without
stability guarantees. Use jj-vfs to evaluate and experiment, and keep important
work in another repository as well.

* **Proof of Concept on `main`:** [jjfsd](crates/jjfsd/README.md) serves one
workspace of jj-daemon as a writable Linux FUSE mount, with a local overlay and
`FUSE_PASSTHROUGH` I/O for ignored files.
[jjfsd-prototype](crates/jjfsd-prototype/src/main.rs) runs as a read-only prototype via
`jjfsd-prototype <MOUNTPOINT> <WORKSPACE_ROOT>`, backed by `jj_lib`, exposing
`commits/<commit_id>/` and `workspaces/<workspace_name>/` trees.
* **In progress:** jj-server and local Git storage backends with shared caching
tiers.
* **Planned:** Background snapshot sync; ranged file reads and partial directory
reads; macOS and Windows support.

## Why VFS

Materialized checkouts write a full copy of tracked files onto local disk for
every workspace. That model fits a single repository on one laptop, yet runs
into multiple bottlenecks as repositories grow and as developers, build farms,
and coding agents work in parallel:

* **Slow Startup on Large Trees and Binaries:** Repositories with large
directories, deep histories, or multi-gigabyte binary assets require long upfront
downloads even when a build, editor, or agent reads a small set of files or byte ranges.
* **Duplicated Working Trees:** Spawning parallel workspaces or short-lived agent
sandboxes copies tracked files once per checkout. Each extra copy multiplies disk
usage, network transfer, and OS page-cache footprint before any tool reads a file.
* **Full-Tree Snapshot Scans:** Discovering local edits on a materialized
filesystem requires walking the directory tree or maintaining a separate
file-watcher daemon. Status and snapshot latency scale with total repository
size, not the edited working set.
* **Checkout and Rebase Disk Churn:** Switching commits or rebasing a stack
rewrites every differing file on disk before returning control. Materializing
merge conflicts writes conflict marker files into the working tree.

jj-vfs keeps startup time, metadata operations, and local disk usage proportional
to the active working set. It hydrates trees and files on demand, shares one
read-only cache across workspaces on a host, and records edits in a thin local overlay.

## How jj-vfs Works

### Projects, Repositories, and Workspaces

When paired with [jj-server](https://github.com/jj-vcs/jj-server), jj-vfs fits
into a three-level model that separates shared codebase history from each
developer's or agent's active state:

* **Projects:** A project owns one isolated pool of immutable commits, directory
trees, symlinks, and file blobs for a codebase. Unrelated codebases live in
separate projects with disjoint histories.
* **Repositories:** A repository belongs to a project and owns an independent
operation log, operation heads, bookmarks, and working-copy pointers (`@`).
Parallel writers append operations without repository locks, and jj-server
merges concurrent heads using jj's 3-way view merge and stored conflicts.
* **Workspaces:** A workspace attaches to a repository and is the unit checked
out into jj-vfs. Mounting a workspace projects its checked-out commit tree
through a local directory on demand, pairing immutable repository objects with
a per-workspace writable overlay. One host can mount multiple isolated workspaces
over a shared read-only cache, and one repository can attach workspaces across
separate hosts.

In local mode, jjfsd mounts workspaces from a local jj repository without a remote server. See the [jj-server README](https://github.com/jj-vcs/jj-server/blob/main/README.md) for server storage options, deployment topologies, and Git import and export workflows.

<!--
Diagram styling and update instructions:
- Mermaid flowchart with rounded nodes, curvy basis arrows, and Light/Dark-adaptive translucent fills (no theme override): solid indigo (#4051B5 / #6C7EE1, white text) for the shared project, medium blue (#4C7BD91E / #4C7BD9) for repositories and the shared mount, subtle blue (#4C7BD908 / #4C7BD9) for workspace checkouts, airy tinted blue panels (#4C7BD908 / #4C7BD955) for subgraphs, and #4C7BD9 arrows. No green, yellow, or red.
- To update: edit the node or edge declarations below and preview the rendered Mermaid block in Markdown.
-->
```mermaid
%%{init: {"themeVariables": {"fontSize": "13px"}, "flowchart": {"curve": "basis", "nodeSpacing": 22, "rankSpacing": 44, "padding": 16, "subGraphTitleMargin": {"top": 8, "bottom": 12}}}}%%
flowchart TD
    classDef project fill:#4051B5,stroke:#6C7EE1,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef repo fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef ws fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef mount fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;

    subgraph Server["jj-server commit store"]
        Project("Project<br/>shared commits, trees, and blobs"):::project
        RepoA("Repository<br/>Alice's op log and bookmarks"):::repo
        RepoB("Repository<br/>agent's op log and bookmarks"):::repo
    end

    subgraph Host["Host running jjfsd"]
        Ws1("Workspace checkout<br/>virtual tree and local overlay"):::ws
        Ws2("Workspace checkout<br/>virtual tree and local overlay"):::ws
        Mount("Shared mount<br/>per-workspace directories"):::mount
    end

    Project --> RepoA
    Project --> RepoB
    RepoA --> Ws1
    RepoB --> Ws2
    Ws1 --> Mount
    Ws2 --> Mount

    style Server fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,rx:12,ry:12
    style Host fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,rx:12,ry:12

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```

Target multi-workspace layout. One project stores a codebase's history once,
each developer or agent owns a repository on top of it, and each workspace
checks out into jj-vfs with its own local overlay under a shared mount with
per-workspace directories.

### Architectural Principles

Detailed architectural principles are guided by high-level goals:

* **API-First and VCS-Agnostic:** Separate filesystem mechanics from VCS logic behind open backend and tool APIs.
* **POSIX Compatibility:** Support unmodified compilers, editors, and build tools.
* **Working-Set Scaling:** Scale startup, metadata, and memory with active files, not total repository size.
* **Portability:** Isolate OS-specific transports behind the core VFS, starting with Linux FUSE and targeting macOS and Windows.
* **Isolation:** Enforce workspace and repository access boundaries across concurrent users and agents.

## Documentation

* **[Design](docs/design.md):** Target architecture, terminology, key design decisions.
* **[Core VFS](crates/core_vfs/src/core_vfs/mod.rs):** The transport-agnostic core that jjfsd mounts with.
* **[One Workspace on Two Machines](docs/two-machines.md):** Build, start jj-server, and mount the same workspace on two Linux machines; an edit on one shows on the other.

The proposed jjfsd migration covers [filesystem contracts](docs/vfs-contracts.md),
[transport and workspace integration](docs/vfs-integration.md) and
[using the core_vfs API](docs/vfs-core-policy.md).

Project and contributor guides:

* **[Contributing](docs/contributing.md)**
* **[Code of Conduct](docs/code-of-conduct.md)**

For server setup, deployment guides, and the full commit store data model, see
the [jj-server documentation](https://github.com/jj-vcs/jj-server#documentation).

## License

Licensed under the [Apache License, Version 2.0](LICENSE); see [Contributing](docs/contributing.md#source-code-headers) for the required source-file copyright header.
