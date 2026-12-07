# Chunking of Large Files

## Summary

jj-vfs splits large files into chunks and describes them with recursive `FileId`
manifests, as the [design
doc](https://github.com/jj-vcs/jj-vfs/blob/main/docs/design.md#large-file-chunking)
on `main` proposes. Chunking logic stays in jj-vfs, and jj-daemon and jj-server
stay chunk-agnostic: they store manifests and enforce generic guardrails, but
never choose or check cut points. The design settles five points left open in
the review of [PR #83](https://github.com/jj-vcs/jj-vfs/pull/83):

* **Deterministic boundaries:** Chunk boundaries are a pure function of the
  file's bytes and a chunker version, fixed per repository. Two machines that
  chunk the same bytes produce the same chunks and the same manifests.
* **Canonical identity:** jj-vfs builds one canonical manifest tree for each
  content, so the `FileId` of a chunked file is the root of a Merkle tree over
  the chunk hashes, and the same bytes get the same id. Recommended over
  accepting several ids for one content, because jj treats a changed `FileId` as
  a changed file. The backend does not verify the cut points, so the guarantee
  holds for writers that follow the chunker; a writer that does not can create a
  second id, never wrong bytes.
* **4 KiB alignment:** Every cut point falls on a multiple of 4 KiB, so a local
  file can be assembled from cached chunks with reflinks. The first chunker is
  fixed-size 1 MiB chunks.
* **Guardrails:** Leaf and manifest hashes use separate domains, every manifest
  records its level and is capped at level 4, every manifest carries
  `total_size`, checked against its children, a root manifest has at least two
  children, and leaves are capped in size.
* **Git export:** A chunked file becomes a Git blob by streaming its bytes
  through Git's blob hash on export. The backend computes and stores that alias;
  it never trusts one from a client. Files up to 1 MiB are one leaf, and their
  `FileId` is their Git blob id in backends that use Git ids.

Chunking is optional per repository. A repository without a chunking
configuration receives whole files through `WriteFile`, as it does today.

## Problem

Today jjfsd reads and writes whole files. `WriteFile` in
[jjfsd.proto](../crates/jjfsd-proto/proto/jjfsd/v1alpha/jjfsd.proto) streams the
full content and returns one id, and a snapshot uploads every byte of every
dirty file. For a 10 GiB file with one changed page, a snapshot uploads 10 GiB
and the backend stores a second 10 GiB object.

The design doc on `main` answers this with manifests: a `FileId` may name a
blob, a chunk, or a manifest that lists child `FileId`s. It leaves open how
chunks are cut, whether the result is canonical, and how it maps back to Git. It
also accepts that distinct ids may name identical content. That rule is fine for
small files, which have one id per backend, but for chunked files it would let
the same bytes get many ids, one per way of cutting them.

## Constraints

* **Chunking stays in jj-vfs:** jj-vfs chooses chunk boundaries because it sees
  the dirty byte ranges, and jj-daemon and jj-server stay chunk-agnostic (design
  doc, "Large-File Chunking"). The review of #83 confirmed that the chunking
  logic stays in the VFS.
* **Backends mint ids:** jj-vfs never parses or builds ids (design doc,
  "VFS-Owned Chunking and Backend-Minted Identifiers").
* **jj compares ids, not bytes:** jj's snapshot, `jj status`, `jj diff` and the
  trivial-merge check in `MergedTree` all decide "unchanged" by `FileId`
  equality. Two ids for the same bytes show up as a modification with an empty
  diff.
* **Message limits:** `ReadFile` and `WriteFile` carry at most 1 MiB per message
  (`MAX_CHUNK_BYTES` in
  [crates/jjfsd-proto/src/lib.rs](../crates/jjfsd-proto/src/lib.rs)), and
  messages are capped at 64 MiB. A manifest node must fit in one message.
* **Reflink granularity:** `FICLONERANGE` on btrfs and xfs clones whole
  filesystem blocks, 4 KiB on common setups, between files on the same
  filesystem. Both the source and the destination offsets must be block-aligned,
  and the length must be a block multiple unless it runs to the end of the
  source file.
* **Untrusted clients:** jj-server serves many clients. A malformed manifest
  from one client must not corrupt reads by another.

## Design

### Chunker

A chunker is a versioned, deterministic function from bytes to cut points,
implemented in jj-vfs. Each repository fixes one chunker version. jj-daemon
stores it as part of the repository's configuration without interpreting it, and
returns it per workspace in `WorkspaceInfo`, because one jj-daemon serves
several repositories over one connection. jjfsd uses that version for every
write to the workspace and refuses to write manifests for a version it does not
implement.

Chunker version 1:

* **Threshold:** Files of at most `T = 1 MiB` are never chunked. They are
  written as one leaf with `WriteFile`, so their id is the backend's ordinary
  file id.
* **Cut points:** Larger files are cut every 1 MiB from offset 0. The last chunk
  holds the remainder and may be shorter.
* **Alignment:** 1 MiB is a multiple of 4 KiB, so every cut point is
  block-aligned. The last chunk ends at end of file, which `FICLONERANGE`
  accepts.

Fixed-size chunks fit the existing 1 MiB message limit and make offset-to-chunk
lookup arithmetic, and a write to one range re-hashes and re-uploads only the
chunks it touches. Their weakness is an insertion or deletion in the middle of a
file: every chunk after the edit shifts and changes. Content-defined chunking
(CDC), which the #83 review raised, avoids that, and a later chunker version can
add it under the rule below.

**Alignment rule for every chunker version:** cut points are multiples of 4 KiB,
as the #83 review suggested for reflink assembly. A CDC chunker meets it by
testing its rolling hash only at 4 KiB offsets. That keeps reflink assembly, but
a CDC chunker restricted this way re-synchronises after an insertion only if the
insertion's length is a multiple of 4 KiB. Whether that still beats fixed-size
chunks on real workloads is an open question, to be answered by measurement
before a version 2 exists.

### Manifests

A manifest node lists its children in file order:

```text
ManifestNode {
  level:           u8             // 1 above leaves, 2 above level-1 nodes, ...
  chunker_version: u32            // opaque to the backend
  total_size:      u64            // bytes below this node
  children:        [(file_id, size: u64)]
}
```

The children of a level-1 node are leaves; the children of a level-`k` node are
manifests of level `k - 1`. jj-vfs builds one canonical shape: leaves are
grouped in runs of `F = 1024` children from the left, those nodes are grouped
again in runs of 1024, and so on until one root remains. A file of `n` chunks
therefore has exactly one manifest tree. With 1 MiB chunks, one level covers 1
GiB, two levels 1 TiB, and three levels 1 PiB.

A node with 1024 children holds about 40 KiB with 32-byte ids, well inside the
message limit. Finding the chunk for an offset reads at most one node per level,
which is the `O(log N)` partial read the design doc claims. jjfsd resolves byte
ranges itself, by walking manifests with `ReadManifest` and reading leaves with
`ReadFile`; the backend never maps offsets to chunks.

### Canonical identity

The `FileId` of a chunked file is the id the backend mints for its root
manifest. Leaf ids depend only on bytes, cut points only on bytes and the
chunker version, and the tree shape only on the chunk count, so the root is a
Merkle root over the chunk hashes. The same bytes give the same `FileId` on
every machine that uses the same repository.

Canonical cut points and fan-out are jj-vfs's rules, and jjfsd checks them on
every manifest it builds. The backend checks only rules that need no chunking
knowledge:

* **On `WriteManifest`:** every child id exists; each child's recorded `size`
  matches its stored size; `total_size` equals the sum of child sizes; level-1
  children are leaves and level-`k` children are manifests of level `k - 1`; the
  level is at most 4.
* **On `WriteFile`:** the content is at most `max_leaf_size`, a plain size limit
  stored with the repository's chunking configuration. jj-vfs sets it to `T`, so
  a file above `T` cannot be stored whole and get a second id.
* **When an id enters a tree:** jj-daemon applies a snapshot entry that names a
  manifest only if the manifest has at least two children. A manifest cannot
  tell at `WriteManifest` whether it will be a root or an interior node, so this
  check runs where the role becomes known. It rejects, for example, a level-2
  root with one full level-1 child: that 1 GiB file already has the canonical id
  of the level-1 node. Every chunked file is larger than `T`, and `T` equals the
  chunk size, so a canonical root always has at least two children.

These checks read stored sizes and levels, never chunk bytes. A request that
fails one gets `INVALID_ARGUMENT`.

They do not make every non-canonical shape impossible: a writer that ignores the
chunker can still cut at other offsets and mint a second id for the same bytes.
That costs a spurious change in `jj status` and some lost dedup, never wrong
content. The design doc's general rule still holds: distinct ids may name
identical content, for example across backends or across chunker versions. For
writers that follow the repository's chunker, the rule tightens to "same bytes,
same id".

Full shape enforcement in the backend, checking every leaf length and node
fan-out, would close that gap but would put the chunker's parameters into
jj-daemon and jj-server, which #83 rules out. This doc aligns with #83 and
accepts the gap.

### Guardrails

* **Hash domain separation:** A leaf id and a manifest id are hashed with
  different prefixes, so a leaf whose bytes happen to look like a manifest node
  can never share its id. In a backend with Git ids, leaves use Git's `blob
  <size>\0` header and manifests a distinct header such as `jj-manifest
  <size>\0`.
* **Depth cap:** Level 4 covers 1 EiB of 1 MiB chunks. The backend refuses a
  higher level, and the strict level rule means a cyclic or hostile manifest
  cannot make a reader loop or recurse without bound.
* **`total_size`:** `StatFile` on a manifest answers from the root's
  `total_size` without reading children, and readers check that the bytes they
  receive add up to it.

### Protocol changes

All changes are additive to `jjfsd.v1alpha` and gated by a `manifests` feature
in `Hello`.

| Change | Purpose |
|---|---|
| `WorkspaceInfo.chunking` (`chunker_version`, `max_leaf_size`) | Per-repository configuration; absent means no chunking |
| `WriteManifest(level, children, total_size)` → `file_id` | Stores one manifest node after the generic checks |
| `ReadManifest(file_id)` → `ManifestNode` | Lets jjfsd resolve ranges and cache chunks by id |
| `StatFileResponse.manifest` | Tells jjfsd that an id names a manifest |

`ReadFile` on a manifest id fails with `INVALID_ARGUMENT`, so range resolution
stays in jj-vfs.

### Write path

A scenario with a 3 GiB file, of which the user overwrites 8 KiB starting 100
bytes past 2 GiB:

1. jjfsd records the dirty range `[2 GiB + 100, 2 GiB + 8292)` on the file's
   overlay entry.
2. A snapshot maps the range to chunk 2048, the first chunk of the third GiB.
3. jjfsd uploads chunk 2048 with `WriteFile` and gets a new leaf id.
4. It rewrites the level-1 node holding children 2048 to 3071 with
   `WriteManifest`.
5. It rewrites the level-2 root, whose three children are the level-1 nodes, and
   gets the new `FileId`.
6. The snapshot reports `File { file_id }` for the path, as it does today, and
   jj-daemon checks that the root has at least two children.

Uploaded bytes: 1 MiB of chunk data plus two manifest nodes, against 3 GiB
today. Appends rewrite the last chunk and the right spine; truncation drops
chunks and rewrites the spine. Writes served through FUSE passthrough do not
report ranges, so the snapshot re-reads the file and re-hashes every chunk;
unchanged chunks keep their ids and are not uploaded again.

### Git export

Git has one blob per file, and a Git blob id cannot be computed from chunk
hashes: it is a sequential hash over `blob <size>\0` followed by every byte.
Export therefore works as follows:

* **Small files:** Files up to `T` are single leaves. In a backend that uses Git
  blob ids, the `FileId` already is the Git blob id, and trees made only of
  small files export unchanged.
* **Chunked files:** The backend walks the manifest generically, streams the
  leaves in order through Git's blob hash, with `total_size` from the root as
  the header size, and writes the blob. It records the alias `FileId → Git blob
  id` so the next export reuses it. The backend computes the alias itself,
  lazily on export or in the background, and never accepts one from a client.
* **Trees and commits:** A tree that contains a chunked file has a different Git
  tree id from its native id, and so do its ancestors and the commits above
  them. Exported history is a derived view with a mapping, as with EdenFS's blob
  alias cache.
* **Import:** A Git blob larger than `T` that arrives through fetch is stored
  whole, under its Git id, as an exception to `max_leaf_size`. It is re-chunked
  into a manifest only when jjfsd writes it again. See open questions.

A local Git repository without a chunking configuration never sees a manifest,
and stays 1:1 with Git.

## Alternatives Considered

| Option | Same bytes, same id | Partial upload | Git export | Cost |
|---|---|---|---|---|
| Canonical Merkle root, built by jj-vfs (chosen) | Yes, for conforming writers | Changed chunks only | Alias above `T` | Chunker fixed per repository |
| Canonical shape enforced by the backend | Yes, for every writer | Changed chunks only | Alias above `T` | Chunker parameters in jj-daemon and jj-server |
| Free-form manifests, any shape accepted | No | Changed chunks only | Alias above `T` | Spurious changes in `jj status`; weaker dedup |
| Whole-file Git blob id for every file | Yes | No: whole-file hash per write | Native | About 17 minutes of hashing per TB at 1 GB/s on each snapshot |
| Pointer blob holding the Merkle root | Yes | Changed chunks only | Pointers unless resolved | Extra object type; export must resolve pointers |
| Content-defined chunks without 4 KiB alignment | Yes | Smallest after insertions | Alias above `T` | Assembly needs a real copy; no reflinks |

**Backend-enforced shape** gives the strongest guarantee but breaks the #83
boundary: every chunker change would need a backend release.

**Free-form manifests** give jj-vfs the most freedom: it could pick chunk sizes
per file or per workload. The price is that equal content stops implying equal
ids. jj would record a modification whenever a file is re-chunked differently,
for example after a jjfsd restart that loses the dirty ranges, and caches keyed
by id would miss. The canonical scheme keeps the freedom at the level of chunker
versions, chosen per repository.

**Whole-file identity** keeps Git compatibility for every file but makes each
snapshot of a large file hash all of it, and gives no partial upload.

**Pointer blobs** keep tree ids Git-shaped but export pointers in place of
content unless export resolves them.

## Open Questions

* **Fan-out:** Is `F = 1024` right? Smaller nodes make each rewrite cheaper;
  larger nodes make trees shallower.
* **CDC:** Does a 4 KiB-aligned CDC chunker dedup enough better than fixed
  chunks on real repositories (models, datasets, disk images, media) to justify
  a version 2?
* **Imported Git blobs:** Should the backend re-chunk large blobs at import, so
  their ids are canonical at once, or keep Git ids until the next write? Keeping
  them means a file can change id without changing bytes, once. Re-chunking at
  import would need the chunker in the backend.
* **Chunker migration:** When a repository moves to a new chunker version, are
  old manifests rewritten in the background, or left alone with the
  cross-version aliasing that implies?
* **SHA-1 repositories:** Git alias computation works for SHA-1 and SHA-256, but
  leaf ids equal Git ids only where the backend uses Git ids. Which backends
  need that?

## Test and Validation Plan

* **Determinism:** Property test that chunking and manifest building are pure
  functions: the same random bytes, split into random write patterns, always
  give the same cut points and the same manifest tree. Run the same test on two
  machines and compare root ids.
* **Generic checks:** Unit tests in the fake CAS
  ([crates/jjfsd/src/fake_cas.rs](../crates/jjfsd/src/fake_cas.rs)) that
  `WriteManifest` rejects a wrong `total_size`, a wrong child size, a missing
  child, a child of the wrong level and a level above 4; that `WriteFile`
  rejects content above `max_leaf_size`; and that a snapshot entry naming a
  one-child manifest is refused.
* **Canonical shape:** Unit tests in jjfsd that its manifest builder never emits
  a short middle leaf, an underfull middle node, or a root with one child.
* **Domain separation:** Test that a leaf whose bytes equal the encoding of a
  manifest node gets a different id from that node.
* **Partial upload:** Integration test that overwriting 8 KiB in a 3 GiB file
  uploads one chunk and two manifest nodes, counted at the fake CAS.
* **Reflink alignment:** Assemble a file from cached chunks with `FICLONERANGE`
  on btrfs and xfs in CI, cache and destination on the same filesystem, and
  compare its bytes and its `FileId` with the original.
* **Git export:** Export a tree with chunked files and compare each blob id with
  `git hash-object` of the assembled file, in SHA-1 and SHA-256 repositories.
* **Measurement gate:** Before chunking is on by default, measure snapshot time
  and uploaded bytes for edit, append and insert workloads on 1 GiB to 100 GiB
  files, against whole-file writes.
