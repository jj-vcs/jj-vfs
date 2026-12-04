// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! An in-memory, mutable directory (README, "VirtualDirectory"). Owner:
//! package A2.
//!
//! * Entries live in memory, name to inode number and file type.
//! * `readdir` is stateless: an entry's offset is stable for the life of the
//!   directory, so inserts and removals during a listing neither repeat nor
//!   skip the other entries. Offsets start at 3 (see `DirectoryBackend::
//!   readdir`). README: `StatelessDirEntries`; the stateful variant is left
//!   out.
//! * New children: `mknod`, `mkdir` and `symlink` ask a [`ChildFactory`] for
//!   the child's backend. Contract note: the README's `VirtualDirectory`
//!   creates core's own `RegularFile` and `SymlinkFile`, which are not in the
//!   code drop; the factory lets jjfsd supply its writable files and lets tests
//!   use [`crate::memory_nodes`].
//! * Children created by a hydrator are added with
//!   [`VirtualDirectory::insert_new_child`] and handed to vfs_core on their
//!   first `lookup` (see [`LookupResult`]).
//!
//! [`LookupResult`]: crate::backends::LookupResult

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::sync::Arc;
use std::time::SystemTime;

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::LookupResult;
use crate::backends::NewChild;
use crate::backends::OpendirResult;
use crate::backends::ReaddirCallback;
use crate::backends::SymlinkBackend;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;

/// Creates the backends of new children for a [`VirtualDirectory`]. README
/// silent; chosen by us (see the module docs).
pub trait ChildFactory: Send + Sync {
    /// A new, empty regular file (or other non-directory node of `kind`)
    /// that will be the entry `name` with inode number `ino`.
    fn new_file(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>>;

    /// A new, empty directory that will be the entry `name` with inode
    /// number `ino`.
    fn new_directory(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>>;

    /// A new symlink to `target` that will be the entry `name` with inode
    /// number `ino`.
    fn new_symlink(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>>;
}

/// First offset a backend hands out (`.` and `..` are 1 and 2).
const FIRST_OFFSET: u64 = 3;

#[derive(Clone, Copy)]
struct Entry {
    ino: INodeNo,
    kind: FileType,
    /// The entry's stable `readdir` offset: assigned once, in insertion
    /// order, and never reused.
    offset: u64,
}

/// An in-memory directory.
pub struct VirtualDirectory {
    attr: BackendAttr,
    factory: Arc<dyn ChildFactory>,
    /// Name to entry; sorted, for `entries` and `get_digest`.
    by_name: BTreeMap<OsString, Entry>,
    /// Offset to name, in listing order.
    by_offset: BTreeMap<u64, OsString>,
    next_offset: u64,
    /// Children vfs_core has not seen; handed over by the first `lookup`.
    pending: HashMap<OsString, NewChild>,
}

impl VirtualDirectory {
    /// An empty directory with the given attributes.
    pub fn new(attr: BackendAttr, factory: Arc<dyn ChildFactory>) -> Self {
        Self {
            attr,
            factory,
            by_name: BTreeMap::new(),
            by_offset: BTreeMap::new(),
            next_offset: FIRST_OFFSET,
            pending: HashMap::new(),
        }
    }

    /// Every entry as `(name, ino, kind)`, sorted by name, including children
    /// not yet handed over to vfs_core. For a product's own walks under
    /// `lock_all` (jjfsd's snapshot and checkout merge), which have no
    /// directory handle. Never calls a backend.
    pub fn entries(&self) -> Vec<(OsString, INodeNo, FileType)> {
        self.by_name
            .iter()
            .map(|(name, e)| (name.clone(), e.ino, e.kind))
            .collect()
    }

    /// Adds an entry whose inode vfs_core has not seen yet; `lookup` hands
    /// `child` over once. Fails with `AlreadyExists` if `name` is taken.
    pub fn insert_new_child(
        &mut self,
        name: OsString,
        ino: INodeNo,
        kind: FileType,
        child: NewChild,
    ) -> VfsResult<()> {
        self.insert(name.clone(), ino, kind)?;
        self.pending.insert(name, child);
        Ok(())
    }

    fn insert(&mut self, name: OsString, ino: INodeNo, kind: FileType) -> VfsResult<()> {
        if self.by_name.contains_key(&name) {
            return Err(VfsError::already_exists(format!(
                "{} already exists",
                name.to_string_lossy()
            )));
        }
        let offset = self.next_offset;
        self.next_offset += 1;
        self.by_offset.insert(offset, name.clone());
        self.by_name.insert(name, Entry { ino, kind, offset });
        Ok(())
    }

    fn touch(&mut self, context: &FsContext<'_>) {
        let now = context.clock.now();
        self.attr.mtime = now;
        self.attr.ctime = now;
    }
}

impl DirectoryBackend for VirtualDirectory {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.by_name.is_empty())
    }

    fn lookup(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        let entry = self.by_name.get(name).ok_or_else(VfsError::not_found)?;
        Ok(LookupResult {
            ino: entry.ino,
            new_child: self.pending.remove(name),
        })
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        ino: INodeNo,
    ) -> VfsResult<OsString> {
        self.by_name
            .iter()
            .find(|(_, e)| e.ino == ino)
            .map(|(name, _)| name.clone())
            .ok_or_else(VfsError::not_found)
    }

    fn get_children_count(&mut self, _context: &FsContext<'_>) -> VfsResult<u64> {
        Ok(self.by_name.len() as u64)
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.insert(name.to_owned(), ino, kind)?;
        self.touch(context);
        Ok(())
    }

    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        let entry = self.by_name.remove(name).ok_or_else(VfsError::not_found)?;
        self.by_offset.remove(&entry.offset);
        self.pending.remove(name);
        self.touch(context);
        Ok(entry.ino)
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        // Stateless: any handle will do. Not cacheable: listings change on
        // checkout and the kernel's directory cache is not invalidated yet.
        Ok(OpendirResult {
            directory_handle: FileHandle::new(0),
            can_cache: false,
        })
    }

    fn readdir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let after = offset.max(FIRST_OFFSET - 1);
        for (entry_offset, name) in self.by_offset.range(after + 1..) {
            let entry = &self.by_name[name];
            if callback(entry.ino, *entry_offset, entry.kind, name) {
                break;
            }
        }
        Ok(())
    }

    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        if self.by_name.contains_key(name) {
            return Err(VfsError::already_exists("entry exists"));
        }
        let child = self
            .factory
            .new_file(context, ino, name, kind, perm, rdev)?;
        self.add_child(context, name, ino, kind)?;
        Ok(child)
    }

    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        if self.by_name.contains_key(name) {
            return Err(VfsError::already_exists("entry exists"));
        }
        let child = self.factory.new_directory(context, ino, name, perm)?;
        self.add_child(context, name, ino, FileType::Directory)?;
        Ok(child)
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        if self.by_name.contains_key(name) {
            return Err(VfsError::already_exists("entry exists"));
        }
        let child = self.factory.new_symlink(context, ino, name, target)?;
        self.add_child(context, name, ino, FileType::Symlink)?;
        Ok(child)
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        _size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        if let Some(atime) = atime {
            self.attr.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.attr.mtime = mtime;
        }
        if let Some(perm) = perm {
            self.attr.perm = perm;
        }
        self.attr.ctime = ctime.unwrap_or_else(|| context.clock.now());
        Ok(self.attr)
    }

    /// SHA-256 over, for each entry in name order: the name's bytes, a zero
    /// byte, the file-type mode bits and the inode number (both little
    /// endian). Hex encoded.
    ///
    /// Limits: it hashes inode numbers, so the same tree has a different
    /// digest in each mount; and it is shallow, covering names, kinds and
    /// inodes but not the content of the children.
    fn get_digest(&mut self, _context: &FsContext<'_>) -> VfsResult<String> {
        let mut data = Vec::new();
        for (name, e) in &self.by_name {
            data.extend_from_slice(name.as_bytes());
            data.push(0);
            data.extend_from_slice(&e.kind.to_mode_bits().to_le_bytes());
            data.extend_from_slice(&e.ino.as_u64().to_le_bytes());
        }
        Ok(sha256_hex(&data))
    }
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Hex SHA-256 of `data` (FIPS 180-4). Local to avoid a new dependency.
fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

#[cfg(test)]
mod sha_tests {
    use super::sha256_hex;

    #[test]
    fn known_vectors() {
        // NIST: 56 bytes, so the length no longer fits in the first block.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Exactly one block of input: the padding is a whole extra block.
        assert_eq!(
            sha256_hex(&[b'a'; 64]),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 100]),
            "2816597888e4a0d3a36b82b83316ab32680eb8f00f8cd3b904d681246d285a0e"
        );
    }
}
