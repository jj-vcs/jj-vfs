// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::any::Any;

use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::StaticFile;
use crate::core_vfs::clock::RealClock;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::user_context::UserContext;

fn with_fs_context<R>(f: impl FnOnce(&FsContext<'_>) -> R) -> R {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("failed to build test runtime");
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let extensions = Extensions::empty();
    let ctx = FsContext {
        user_context: UserContext::new(1000, 1000),
        origin: OpOrigin::ANONYMOUS,
        inode_store: &inode_store,
        clock: &RealClock,
        extensions: &extensions,
        rt: rt.handle(),
    };
    f(&ctx)
}

#[test]
fn static_file_getattr_and_reads() {
    with_fs_context(|ctx| {
        let mut file = StaticFile::new(b"hello world".to_vec());

        let attr = file.getattr(ctx).expect("getattr must succeed");
        assert_eq!(attr.kind, FileType::RegularFile);
        assert_eq!(attr.perm, 0o444);
        assert_eq!(attr.size, 11);

        let mut buf = [0u8; 5];
        assert_eq!(file.read(ctx, None, 0, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");

        assert_eq!(
            file.read(ctx, Some(FileDescriptor::Stateless), 6, &mut buf)
                .unwrap(),
            5
        );
        assert_eq!(&buf, b"world");

        // Past EOF returns 0.
        assert_eq!(file.read(ctx, None, 11, &mut buf).unwrap(), 0);
        assert_eq!(file.read(ctx, None, 100, &mut buf).unwrap(), 0);

        // Negative offset returns EINVAL.
        let err = file.read(ctx, None, -1, &mut buf).unwrap_err();
        assert_eq!(err.errno(), libc::EINVAL);
    });
}

#[test]
fn static_file_rejects_writes_setattr_and_native_handles() {
    with_fs_context(|ctx| {
        let mut file = StaticFile::new(b"data".to_vec());
        let native = Some(FileDescriptor::NativeHandle(FileHandle::new(7)));

        let mut buf = [0u8; 4];
        assert_eq!(
            file.read(ctx, native.clone(), 0, &mut buf)
                .unwrap_err()
                .errno(),
            libc::EINVAL
        );
        assert_eq!(
            file.write(ctx, None, 0, b"x").unwrap_err().errno(),
            libc::EPERM
        );
        assert_eq!(
            file.write(ctx, native.clone(), 0, b"x")
                .unwrap_err()
                .errno(),
            libc::EINVAL
        );
        assert_eq!(
            file.setattr(ctx, None, Some(0), None, None, None, None)
                .unwrap_err()
                .errno(),
            libc::EPERM
        );
        assert_eq!(
            file.setattr(ctx, native, Some(0), None, None, None, None)
                .unwrap_err()
                .errno(),
            libc::EINVAL
        );
    });
}

#[test]
fn file_backend_upcasts_to_any_for_downcasting() {
    let mut boxed: Box<dyn FileBackend> = Box::new(StaticFile::new(b"abc".to_vec()));
    let as_any: &dyn Any = boxed.as_ref();
    assert!(as_any.downcast_ref::<StaticFile>().is_some());

    let as_any_mut: &mut dyn Any = boxed.as_mut();
    assert!(as_any_mut.downcast_mut::<StaticFile>().is_some());
}
