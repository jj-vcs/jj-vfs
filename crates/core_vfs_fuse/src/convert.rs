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

//! Conversions between fuser's types and `core_vfs`'s.

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::op_context::OpOrigin;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::TimeOrNow;
use core_vfs::core_vfs::user_context::UserContext;

/// What the kernel sends for a caller it has no id for.
const NO_ID: u32 = u32::MAX;

pub(crate) fn caller(req: &fuser::Request, origin: OpOrigin) -> OpContext {
    OpContext::with_origin(user(req.uid(), req.gid(), req.pid()), origin)
}

/// fuser has no ids only on an idmapped mount, which the session never asks
/// for (`FUSE_ALLOW_IDMAP`), or for a caller that does not map into the
/// mount's user namespace. [`NO_ID`] then owns nothing and is never root.
fn user(uid: Option<u32>, gid: Option<u32>, pid: u32) -> UserContext {
    UserContext::with_pid(uid.unwrap_or(NO_ID), gid.unwrap_or(NO_ID), pid)
}

pub(crate) fn inode(ino: fuser::INodeNo) -> InodeId {
    InodeId::new(ino.0)
}

pub(crate) fn fuser_inode(ino: InodeId) -> fuser::INodeNo {
    fuser::INodeNo(ino.as_u64())
}

pub(crate) fn fuser_kind(kind: FileType) -> fuser::FileType {
    match kind {
        FileType::NamedPipe => fuser::FileType::NamedPipe,
        FileType::CharDevice => fuser::FileType::CharDevice,
        FileType::BlockDevice => fuser::FileType::BlockDevice,
        FileType::Directory => fuser::FileType::Directory,
        FileType::RegularFile => fuser::FileType::RegularFile,
        FileType::Symlink => fuser::FileType::Symlink,
        FileType::Socket => fuser::FileType::Socket,
    }
}

pub(crate) fn fuser_attr(attr: &FileAttr) -> fuser::FileAttr {
    fuser::FileAttr {
        ino: fuser_inode(attr.ino),
        size: attr.size,
        blocks: attr.blocks,
        atime: attr.atime,
        mtime: attr.mtime,
        ctime: attr.ctime,
        crtime: attr.crtime,
        kind: fuser_kind(attr.kind),
        perm: attr.perm,
        nlink: attr.nlink,
        uid: attr.uid,
        gid: attr.gid,
        rdev: attr.rdev,
        blksize: attr.blksize,
        flags: attr.flags,
    }
}

pub(crate) fn time(time: fuser::TimeOrNow) -> TimeOrNow {
    match time {
        fuser::TimeOrNow::SpecificTime(time) => TimeOrNow::SpecificTime(time),
        fuser::TimeOrNow::Now => TimeOrNow::Now,
    }
}

#[cfg(test)]
#[path = "tests/convert_test.rs"]
mod convert_test;
