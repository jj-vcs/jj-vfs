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
//! What the kernel this runs on does, asked with a file system that has nothing
//! to do with jjfsd, so that no scenario has to know it by a version.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use fuser::Errno;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::Filesystem;
use fuser::FopenFlags;
use fuser::Generation;
use fuser::INodeNo;
use fuser::LockOwner;
use fuser::OpenFlags;
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyEmpty;
use fuser::ReplyEntry;
use fuser::ReplyOpen;
use fuser::ReplyWrite;
use fuser::Request;
use fuser::WriteFlags;

/// Cached for longer than any test takes.
const TTL: Duration = Duration::from_secs(3600);
const FILE: INodeNo = INodeNo(2);
const BYTES: &[u8] = b"kept";

/// One file, `f`, that opens for writing and refuses every write.
struct Refuses {
    owner: (u32, u32),
    how_opened: FopenFlags,
    /// If set, the end of an open file is answered at a message only.
    held: Option<Mutex<Receiver<()>>>,
}

impl Refuses {
    fn new(mount: &Path, how_opened: FopenFlags, held: Option<Receiver<()>>) -> Self {
        let owner = fs::metadata(mount).expect("a directory to mount on");
        Self {
            owner: (owner.uid(), owner.gid()),
            how_opened,
            held: held.map(Mutex::new),
        }
    }

    fn attr(&self, ino: INodeNo) -> FileAttr {
        let (kind, size) = match ino {
            FILE => (FileType::RegularFile, BYTES.len() as u64),
            _ => (FileType::Directory, 0),
        };
        let time = SystemTime::UNIX_EPOCH;
        FileAttr {
            ino,
            size,
            blocks: 0,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind,
            perm: 0o700,
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

impl Filesystem for Refuses {
    fn lookup(&self, _: &Request, _: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if name == "f" {
            reply.entry(&TTL, &self.attr(FILE), Generation(0));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        reply.attr(&TTL, &self.attr(ino));
    }

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        reply.opened(FileHandle(0), self.how_opened);
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        _: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let start = BYTES.len().min(offset as usize);
        reply.data(&BYTES[start..]);
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: u64,
        _: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        reply.error(Errno::EROFS);
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(held) = &self.held {
            // An error means that the test is over.
            held.lock().expect("one thread takes it").recv().ok();
        }
        reply.ok();
    }
}

/// Whether the kernel goes on showing the bytes of a write that the file system
/// refused, over bytes it had cached. Linux 7.1 does not, 7.3.8 and 7.3.10 do.
pub fn keeps_refused_bytes() -> bool {
    shows_refused_bytes(FopenFlags::FOPEN_KEEP_CACHE)
}

fn shows_refused_bytes(how_opened: FopenFlags) -> bool {
    let dir = tempfile::tempdir().expect("a directory to mount on");
    let refuses = Refuses::new(dir.path(), how_opened, None);
    let session = fuser::spawn_mount(refuses, dir.path(), &fuser::Config::default())
        .expect("a mount to ask the kernel with");
    let path = dir.path().join("f");
    let file = fs::OpenOptions::new().write(true).open(&path);
    let file = file.expect("the file of the probe");
    let before = fs::read(&path).expect("its bytes");
    let refused = file.write_all_at(b"#", 0).map_err(|e| e.raw_os_error());
    let after = fs::read(&path).expect("its bytes after the write");
    drop(file);
    session.umount_and_join().expect("the end of the probe");
    assert_eq!((&before[..], refused), (BYTES, Err(Some(libc::EROFS))));
    assert!(after == BYTES || after == b"#ept", "{after:?}");
    after != BYTES
}

/// Waits until the file system at `mount` has answered every request, also one
/// that no call waits for, like the end of an open file. False if it has not
/// within `limit`, or if this machine does not show it.
pub fn all_answered(mount: &Path, limit: Duration) -> bool {
    let device = fs::metadata(mount).expect("the mount").dev();
    let number = libc::minor(device);
    let waiting = format!("/sys/fs/fuse/connections/{number}/waiting");
    let deadline = Instant::now() + limit;
    loop {
        match fs::read_to_string(&waiting) {
            Ok(count) if count.trim() == "0" => return true,
            Ok(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness;

    /// A file that is read past the cache is what a kernel that drops the bytes
    /// looks like: the probe must be able to say no.
    #[test]
    fn the_probe_sees_refused_bytes_only_in_the_cache() {
        let _watch = crate::watch::for_self_test(harness::SCENARIO_LIMIT);
        if harness::prerequisites("refused bytes self test", harness::MOUNT) {
            assert!(!shows_refused_bytes(FopenFlags::FOPEN_DIRECT_IO));
            keeps_refused_bytes();
        }
    }

    /// A close comes back before the file system has heard of it.
    #[test]
    fn a_close_is_open_until_the_file_system_has_answered_it() {
        let _watch = crate::watch::for_self_test(harness::SCENARIO_LIMIT);
        if !harness::prerequisites("open requests self test", harness::MOUNT) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (answer, held) = std::sync::mpsc::channel();
        let refuses = Refuses::new(dir.path(), FopenFlags::empty(), Some(held));
        let session = fuser::spawn_mount(refuses, dir.path(), &fuser::Config::default()).unwrap();
        let file = fs::File::open(dir.path().join("f")).unwrap();
        if !all_answered(dir.path(), Duration::from_secs(60)) {
            harness::loud("SKIPPED open requests self test: no /sys/fs/fuse/connections");
            return;
        }
        drop(file);
        // A process that another test starts has a copy of the file until it
        // runs its program, and only the last one ends the open.
        let deadline = Instant::now() + Duration::from_secs(60);
        while all_answered(dir.path(), Duration::ZERO) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let early = all_answered(dir.path(), Duration::from_millis(200));
        answer.send(()).unwrap();
        assert!(!early, "nobody had answered the close");
        assert!(all_answered(dir.path(), Duration::from_secs(60)));
        session.umount_and_join().unwrap();
    }
}
