# Documentation and RFC Instructions

Apply these conventions alongside [AGENTS.md](../AGENTS.md) when drafting or editing design documents, RFCs, architecture specifications, and guides under `docs/` or [README.md](../README.md).

## Document Structure and Engineering Proposals

* **Bottom-Line-Up-Front (BLUF) Summary:** Open every design document, RFC, and specification with `## Summary` stating the final architectural decisions and chosen approach upfront. When requesting a decision, list the decision questions, candidate options, trade-offs, and recommended default in `## Summary`.
* **No Self-Referential Preambles:** Never open documents or sections with meta-phrases ("This document outlines...", "This RFC proposes..."). Start with system behavior, constraints, or decisions.
* **Separate Current Code From Planned Design:** Distinguish what runs on `main` today from planned architecture, and add CLI commands to quickstart guides in the commits that implement them. Every relative link must resolve to a path present in that commit.
* **Ground Designs in Precedent and Trade-Offs:** Build on `jj_lib` traits (`Backend`, `OpStore`, `OpHeadsStore`, `WorkingCopy`, `MergedTree`), `fuser`, and [gitoxide](https://github.com/GitoxideLabs/gitoxide), compare options in compact trade-off tables, illustrate state transitions with a 5-to-10 line concrete scenario, sequence invasive changes behind measurement gates, and target 300 to 450 lines per proposal.

## Prose Style, Naming, and Linking

* **Direct Language (No `-ly` Adverbs or Weasel Words):** Strip subjective `-ly` adverbs (*typically*, *seamlessly*, *easily*, *simply*, *significantly*), marketing adjectives (*robust*, *revolutionary*), and weasel words. Substantiate superlatives with measurements.
* **Propose, Don't Oppose:** Open sentences with affirmative descriptions rather than opposition ("Rather than...", "Instead of...", "Unlike Git...").
* **Headings, Lists, and Dashes:** Use unnumbered, unbolded headings (`# Title`, `## Section`), bold only short bullet lead-in labels (`* **Latency:** ...`) in flat lists, avoid stuffed parentheticals, and use spaced hyphens (`expression - expression`) instead of em dashes or unspaced clause hyphens.
* **Naming and Backticks:** Refer to the VCS as jj (mention "Jujutsu" at most once in [README.md](../README.md)). Reserve backticks for CLI invocations (`jj status`, `jj fix -s @`), flags, environment variables, and literal code/file identifiers (`WorkingCopy`, `CommitId`, `Merge<TreeId>`, `fuser::Filesystem`). Write project and binary names without backticks (jj, jj-vfs, jjfsd, jj-server), linking first mentions.
* **Relative In-Repo Links:** Link repository files with relative paths without backticks - such as [crates/jjfsd/src/lib.rs](../crates/jjfsd/src/lib.rs) - so links work across forks and branches. Never include `file:///` links.

## Diagram Conventions (Mermaid)

Keep Mermaid `flowchart` and `sequenceDiagram` blocks under 850px wide with `<br/>` wraps, matching [README.md](../README.md): rounded boxes (`rx:10,ry:10`), `basis` curves, `#4C7BD9` 1.5px arrows, and no green, yellow, or red fills. Omit `"theme"` on flowcharts (and `color:` on translucent nodes) so GitHub adapts Light/Dark text and edge labels; style subgraphs `fill:#4C7BD908,stroke:#4C7BD955,stroke-width:1.5px,rx:12,ry:12`. Use `-->` for primary paths, `-.->` for optional/planned paths, `stroke-dasharray:5 4` for companion/planned items, cylinders only for storage, and an HTML palette/edit comment above each diagram.

* **Roles:** Indigo (#4051B5/#6C7EE1, white text) focal daemon/project; subtle blue (#4C7BD908/#4C7BD9) clients/transports/workspaces/entry; medium blue (#4C7BD91E/#4C7BD9) repos/mounts/directory backends/local stores; sky (#2F9FDF24/#2F9FDF) traits/object stores; amber (#E07A3824/#D9732B) mutable state; violet (#8E6CC424/#8E6CC4) concurrency/handles/caches.
* **Sequences:** `"theme": "base"`, indigo actors, `#223052` notes/blocks (`#EDF2FA` text), `#4C7BD9` lifelines; no semicolons in `Note` lines.

<!--
Diagram styling: Mermaid flowchart LR with Light/Dark-adaptive jj palette and basis arrows. Edit below and preview in Markdown.
-->
```mermaid
%%{init: {"themeVariables": {"fontSize": "13px"}, "flowchart": {"curve": "basis", "nodeSpacing": 20, "rankSpacing": 34, "padding": 10}}}%%
flowchart LR
    classDef client fill:#4C7BD908,stroke:#4C7BD9,stroke-width:1.5px,rx:10,ry:10;
    classDef daemon fill:#4051B5,stroke:#6C7EE1,stroke-width:1.5px,color:#FFFFFF,rx:10,ry:10;
    classDef store fill:#4C7BD91E,stroke:#4C7BD9,stroke-width:1.5px;

    App("Tools & jj CLI<br/>POSIX File Ops"):::client
    Fuse("Linux FUSE<br/>/dev/fuse"):::client
    Daemon("jjfsd<br/>Inode Map & Blob CAS"):::daemon
    Store[("jj_lib Backend<br/>Local Git or<br/>Commit Cloud")]:::store

    App --> Fuse --> Daemon --> Store

    linkStyle default stroke:#4C7BD9,stroke-width:1.5px
```
