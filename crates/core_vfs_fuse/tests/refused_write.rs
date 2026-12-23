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

//! A write that the file system refuses fails for the program that made it, and
//! takes nothing along that another one stored.
//!
//! The kernel goes on showing the refused bytes until it drops the page. Making
//! it drop them is no way out: it would write back the page first, and lose
//! what is refused then.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::BufRead as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs_fuse::AttrReply;
use core_vfs_fuse::DataReply;
use core_vfs_fuse::EmptyReply;
use core_vfs_fuse::EntryReply;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::OpenReply;
use core_vfs_fuse::Operations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::WriteReply;
use core_vfs_fuse::Writer;

use crate::common::LONG;
use crate::common::MountPoint;
use crate::common::PATIENCE;
use crate::common::can_mount;
use crate::common::config;

const FILE: InodeId = InodeId::new(2);
const PAGE: usize = 4096;

/// What becomes of a write.
#[derive(Clone, Copy)]
enum Fate {
    Stored,
    Refused(i32),
}

struct State {
    bytes: Vec<u8>,
    fate: Fate,
    writers: Vec<Writer>,
}

/// One file, `f`, which the kernel may cache for as long as it likes.
struct OneFile {
    owner: (u32, u32),
    state: Mutex<State>,
}

impl OneFile {
    fn attr(&self, ino: InodeId) -> FileAttr {
        let file = ino == FILE;
        FileAttr {
            ino,
            size: if file {
                self.state.lock().unwrap().bytes.len() as u64
            } else {
                0
            },
            kind: if file {
                FileType::RegularFile
            } else {
                FileType::Directory
            },
            perm: 0o700,
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            blksize: PAGE as u32,
            ..FileAttr::zero()
        }
    }
}

impl Operations for OneFile {
    fn lookup(&self, _caller: &OpContext, _parent: InodeId, name: &OsStr, reply: EntryReply) {
        if name != "f" {
            return reply.not_found(false);
        }
        reply.entry(&EntryResult {
            attr: self.attr(FILE),
            can_cache_attr: true,
            can_cache_name: true,
        });
    }

    fn getattr(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: Option<FileHandle>,
        reply: AttrReply,
    ) {
        reply.attr(&AttrResult {
            attr: self.attr(ino),
            can_cache: true,
        });
    }

    fn open(&self, _caller: &OpContext, _ino: InodeId, _flags: OpenFlags, reply: OpenReply) {
        reply.opened(FileHandle::new(1), true);
    }

    fn read(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        reply: DataReply,
    ) {
        let state = self.state.lock().unwrap();
        let rest = state.bytes.get(offset as usize..).unwrap_or_default();
        reply.data(&rest[..rest.len().min(size as usize)]);
    }

    fn write(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        writer: Writer,
        reply: WriteReply,
    ) {
        let mut state = self.state.lock().unwrap();
        state.writers.push(writer);
        let stored = match state.fate {
            Fate::Stored => data.len(),
            Fate::Refused(errno) => return reply.error(&VfsError::from_errno(errno)),
        };
        let start = offset as usize;
        let end = state.bytes.len().max(start + stored);
        state.bytes.resize(end, 0);
        state.bytes[start..start + stored].copy_from_slice(&data[..stored]);
        reply.written(stored as u32);
    }

    fn release(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        reply.ok();
    }

    fn flush(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        reply.ok();
    }

    fn fsync(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _datasync: bool,
        reply: EmptyReply,
    ) {
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _datasync: bool,
        reply: EmptyReply,
    ) {
        reply.ok();
    }
}

struct Fixture {
    session: Session,
    fs: Arc<OneFile>,
    invalidator: Invalidator,
    path: PathBuf,
    // Dropped last: the session is mounted there.
    _at: MountPoint,
}

impl Fixture {
    /// The file has `pages` pages of `a`, and the kernel has them all cached.
    fn new(pages: usize) -> Self {
        let at = MountPoint::new();
        let fs = Arc::new(OneFile {
            owner: at.owner,
            state: Mutex::new(State {
                bytes: vec![b'a'; pages * PAGE],
                fate: Fate::Stored,
                writers: Vec::new(),
            }),
        });
        let invalidator = Invalidator::new();
        let config = SessionConfig {
            cache: LONG,
            ..config(2)
        };
        let session = Session::mount(fs.clone(), &at.path, &config, &invalidator).unwrap();
        let path = at.path.join("f");
        assert_eq!(fs::read(&path).unwrap(), vec![b'a'; pages * PAGE]);
        Self {
            session,
            fs,
            invalidator,
            path,
            _at: at,
        }
    }

    fn next(&self, fate: Fate) {
        self.fs.state.lock().unwrap().fate = fate;
    }
}

/// Changes a mapping of the file, then writes to the same page, one step for
/// each line of input. A program of its own, so that the test needs no `mmap`.
const MAPS_AND_WRITES: &str = r#"
import mmap, os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
mapping = mmap.mmap(fd, 4096)
mapping[2000:2006] = b"MAPPED"
try: os.pwrite(fd, b"new", 0)
except OSError as error: print(error.errno, flush=True)
sys.stdin.readline()
try: mapping.flush(); print("synced", flush=True)
except OSError as error: print(error, flush=True)
"#;

/// The disk is full for a moment. The write gets its error, but what the
/// program had put into the same page with a mapping is not lost.
#[test]
fn a_refused_write_does_not_lose_what_was_stored_through_a_mapping() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new(1);
    f.next(Fate::Refused(libc::ENOSPC));
    let mut program = Command::new("python3")
        .args(["-c", MAPS_AND_WRITES])
        .arg(&f.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = io::BufReader::new(program.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), libc::ENOSPC.to_string());
    f.invalidator.flush(PATIENCE).unwrap();
    f.next(Fate::Stored);
    program.stdin.take().unwrap().write_all(b"\n").unwrap();
    let synced = lines.next().unwrap().unwrap();
    program.wait().unwrap();
    f.session.unmount().unwrap();
    let state = f.fs.state.lock().unwrap();
    let stored = &state.bytes[2000..2006];
    assert_eq!((synced.as_str(), stored), ("synced", &b"MAPPED"[..]));
    // The file system can tell them apart.
    let writers = &state.writers[..];
    assert!(
        matches!(writers, [Writer::Program(_), Writer::Kernel]),
        "{writers:?}"
    );
}
