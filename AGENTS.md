# Agent Instructions

Use these rules when reading, editing, testing, or reviewing code in [jj-vfs](https://github.com/jj-vcs/jj-vfs). When drafting or editing design documents, RFCs, or architecture guides under `docs/` or [README.md](README.md), also follow [docs/AGENTS.md](docs/AGENTS.md).

## Target Branch

* **Open Pull Requests Against `main`:** Base every pull request on `main`. Start new work from `main@origin`, pass `--base main` to `gh pr create`, and check the base branch before submitting.

## Workspace Crates and Binary Surfaces

* **Core VFS ([crates/core_vfs](crates/core_vfs/src/lib.rs), `core_vfs`):** Transport-agnostic core that `jjfsd` mounts with: node backend traits, inode store, locking and operation semantics.
* **Legacy core ([crates/core_vfs_reimpl](crates/core_vfs_reimpl/src/lib.rs), `core_vfs_reimpl`):** The core of before, with its own `Filesystem` dispatch. Only `jjfsd-legacy` mounts with it, and the `jjfsd` library still uses it. Its [README](crates/core_vfs_reimpl/README.md) is binding.
* **FUSE Transport ([crates/core_vfs_fuse](crates/core_vfs_fuse/src/lib.rs), `core_vfs_fuse`):** Mounts a file system, turns kernel requests into calls of its `Operations` with owned replies, counts the kernel's references and sends cache invalidations. Its `ReadOnly` serves a `core_vfs` file system for reading, its `ReadWrite` one that also implements `WriteOperations`. Depends on `core_vfs` for its types, never on jjfsd, an object store client or protobuf.
* **Legacy jjfsd ([crates/jjfsd-legacy](crates/jjfsd-legacy/src/main.rs), `jjfsd-legacy`):** The jjfsd of before, on `core_vfs_reimpl`. Only tests use it, to compare `jjfsd` with it. It goes with `core_vfs_reimpl`. Neither falls back to the other.
* **Protocol ([crates/jjfsd-proto](crates/jjfsd-proto/src/lib.rs), `jjfsd-proto`):** The `jjfsd.v1alpha` gRPC protocol between jjfsd and jj-daemon.
* **FUSE Daemon ([crates/jjfsd](crates/jjfsd/src/lib.rs), `jjfsd`):** Serves one jj workspace from jj-daemon over Linux FUSE, through `core_vfs` and `core_vfs_fuse`. Links `jj_lib` only for the gitignore matcher and to know its version, never for a repository.
* **Prototype ([crates/jjfsd-prototype](crates/jjfsd-prototype/src/lib.rs), `jjfsd-prototype`):** The earlier read-only FUSE prototype backed by `jj_lib` repositories, kept until `jjfsd` replaces it.

## Codebase and Comment Conventions

* **Match Implementation Scope:** Keep code changes focused on the requested behavior and active FUSE/backend surface without introducing speculative distributed machinery unless specified by the task or a design doc in `docs/`.
* **Module-Level `//!` Invariant Headers in Rust:** Every crate root (`lib.rs`) and core domain module must begin with a concise 15-to-25 line `//!` docblock stating facts that cannot be inferred from the local AST alone:
  * **Authority and Crash-Safety Ordering:** Write, journal, and snapshot ordering across local overlay files, `OpStore` commits, and working-copy state, and how interrupted operations recover.
  * **Concurrency and Invalidation Invariants:** Inode-table locking, kernel entry/attribute TTL assumptions, and cache invalidation ordering.
  * **FUSE, IPC, and RPC Boundaries:** Kernel FUSE reply contracts (`ENOENT`, `EROFS`, `EIO`), local socket authentication, and remote backend retry guarantees.
* **Proto-First IPC/RPC Contracts:** When defining `.proto` schemas for daemon control or remote backends, document idempotency, cursor invariants, and status codes on `service`, `rpc`, and `message` definitions rather than burying them in handler code.
* **Write "Why", Not "What" Comments:** Omit line-by-line comments that restate Rust syntax. Keep `AGENTS.md` files under 1,500 tokens with no manual line-number maps or perishable file lists.
* **Actionable CLI and Daemon Errors:** Teach [jj](https://github.com/jj-vcs/jj)'s mental model in user-facing errors - working-copy-as-a-commit (`@`), bookmarks, algebraic conflicts (`Merge<TreeId>`), and the operation log (`jj op log` and `jj undo`) - with runnable remediation commands.

## Version Control Hygiene With jj

* **No Co-Author or Attribution Trailers:** Commit messages carry no `Co-authored-by:` trailer and no other trailer that credits a tool, a coding agent, or a person. Every author of a commit must have signed the Google CLA, and the CLA check blocks the merge of a pull request whose commits name an author who has not, including a coding agent. Remove any such trailer that a tool adds by default; fix an existing commit with `jj describe` before pushing.
* **Auto-Format Modified Files With `jj fix`:** Run `jj fix -s @` - or `jj fix -s <base>` across a commit stack - after editing Rust source files so formatting stays scoped to modified files without introducing rebase conflicts, and reserve `cargo +nightly fmt --all` for standalone workspace-wide formatting commits. Configure `fix.tools.rustfmt` once per checkout to match [rustfmt.toml](rustfmt.toml) and CI with `jj config set --repo fix.tools.rustfmt '{ command = ["rustfmt", "+nightly", "--emit", "stdout"], patterns = ["glob:**/*.rs & ~glob:**/generated/**"] }'`. Generated code under `generated/` directories is never formatted by hand or by `jj fix`; regenerate it instead.
* **Toolchain, Clippy and Fmt:** [rust-toolchain.toml](rust-toolchain.toml) pins the exact Rust version that CI's clippy job installs, and rustup picks it up automatically; check that `cargo --version` shows 1.100.1 first (another Rust earlier on `PATH` wins otherwise). The only clippy command, identical to [ci.yml](.github/workflows/ci.yml): `cargo clippy --all-features --workspace --all-targets -- -D warnings`. The only fmt command, identical to `ci.yml`: `cargo +nightly fmt --all -- --check`. Fmt needs nightly because [rustfmt.toml](rustfmt.toml) sets nightly-only options (`wrap_comments`, `format_strings`, `error_on_line_overflow`, `group_imports`, `imports_granularity`); stable rustfmt ignores them and formats differently. Never run clippy on nightly.
* **Split and Describe Task Changes:** After changing tracked files, inspect `jj status` and run `jj split -m "<concise description>" -- <explicit paths>`. Pass each task path by name, including both paths for renames or moves, so unrelated changes stay in `@`.
