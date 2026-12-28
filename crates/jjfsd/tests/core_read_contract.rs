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

//! Exercise the target dispatcher with a production clean file before changing
//! the daemon. The fixture owns one file, or two for the handle test, and uses
//! the existing CAS extensions. There is no overlay, so a large file is read
//! with `ReadFile` and never through jj-daemon's descriptor. Logical handles
//! belong to the target store. The descriptor is stateless
//! across opens and never borrows a kernel backing file. There is no namespace,
//! dirty overlay, mount, or implicit fallback to the legacy dispatcher.

mod read_support;

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::test_fs_context::TestFsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_reimpl::backends::FileBackend as LegacyFile;
use core_vfs_reimpl::error::VfsError as LegacyError;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use read_support::Env;

struct CleanFile {
    file: JjFile,
    opens: usize,
    env: Arc<Env>,
}

impl FileBackend for CleanFile {
    fn open(&mut self, _: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        if flags.bits() & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY {
            return Err(VfsError::from_errno(libc::EROFS));
        }
        self.opens += 1;
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            // As the production file answers. Nothing here acts on it.
            can_cache: true,
        })
    }

    fn release(&mut self, _: &FsContext<'_>, _: FileDescriptor) -> VfsResult<()> {
        // The target calls release for each handle. JjFile evicts its clean
        // cache on release, so forward the final close alone.
        self.opens -= 1;
        if self.opens == 0 {
            self.file
                .release(
                    &self.env.context(),
                    core_vfs_reimpl::backends::FileDescriptor::Stateless,
                )
                .map_err(|e| VfsError::from_errno(e.errno()))?;
        }
        Ok(())
    }

    fn read(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        offset: i64,
        buf: &mut [u8],
    ) -> VfsResult<usize> {
        // VfsCore dispatches once. A short JjFile read can end at a cache
        // window boundary while the file still has data.
        let context = self.env.context();
        let mut filled = 0;
        while filled < buf.len() {
            let position = offset.saturating_add(filled as i64);
            let n = self
                .file
                .read(&context, None, position, &mut buf[filled..])
                .map_err(|e| VfsError::from_errno(e.errno()))?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        Ok(filled)
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let attr = self
            .file
            .getattr(&self.env.context())
            .map_err(|e| VfsError::from_errno(e.errno()))?;
        Ok(BackendAttr {
            size: attr.size,
            perm: attr.perm,
            kind: FileType::RegularFile,
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
            blksize: attr.blksize,
        })
    }

    fn write(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        _: &[u8],
    ) -> VfsResult<u32> {
        Err(VfsError::from_errno(libc::EROFS))
    }

    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(VfsError::from_errno(libc::EROFS))
    }
}

const FILE: InodeId = InodeId::new(2);
const OTHER: InodeId = InodeId::new(3);
/// The most that a clean file fetches and keeps at once.
const WINDOW: usize = 4 << 20;
/// Longer than a clean file remembers a failed fetch (1 s).
const AFTER_FAILURE_HOLD: Duration = Duration::from_millis(1100);

fn store_file(ctx: &TestFsContext, env: &Arc<Env>, ino: InodeId, bytes: &[u8], executable: bool) {
    let id = env.cas.insert_file(bytes);
    ctx.inode_store().store_inode(Inode::new(
        &ctx.op_context().user,
        ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(CleanFile {
                file: JjFile::clean(id, "src/file".into(), executable, None),
                opens: 0,
                env: env.clone(),
            }),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
}

fn fixture(bytes: &[u8], executable: bool) -> (VfsCore, TestFsContext, Arc<Env>) {
    let env = Arc::new(Env::new(Arc::new(FakeCas::new())));
    let ctx = TestFsContext::new().with_runtime(env.rt.handle().clone());
    store_file(&ctx, &env, FILE, bytes, executable);
    let core = VfsCore::new(
        ctx.runtime().clone(),
        ctx.clock().clone(),
        ctx.inode_store().clone(),
        ctx.extensions().clone(),
        Arc::new(FsObservers::empty()),
    );
    (core, ctx, env)
}

#[test]
fn two_opens_preserve_ranges_modes_and_eof() {
    for (bytes, executable) in [(vec![], false), (read_support::pattern(131_075), true)] {
        let (core, ctx, _) = fixture(&bytes, executable);
        let op = ctx.op_context();
        let attr = core.getattr(&op, FILE).unwrap().attr;
        assert_eq!(attr.size, bytes.len() as u64);
        assert_eq!(attr.perm, if executable { 0o755 } else { 0o644 });
        let open = || {
            core.open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
                .unwrap()
                .fh
        };
        let first = open();
        let second = open();
        assert_ne!(first, second);
        assert_eq!(
            core.read(&op, FILE, first, 0, 1).unwrap(),
            &bytes[..bytes.len().min(1)]
        );
        core.release(&op, FILE, first).unwrap();
        assert_eq!(
            core.read(&op, FILE, first, 0, 1).unwrap_err().errno(),
            libc::EINVAL
        );
        assert_eq!(
            core.release(&op, FILE, first).unwrap_err().errno(),
            libc::EINVAL
        );
        for (offset, size) in [
            (0, 0),
            (0, 17),
            (253, 8192),
            (131_070, 20),
            (bytes.len(), 8),
            (bytes.len() + 1, 1),
        ] {
            let got = core
                .read(&op, FILE, second, offset as u64, size as u32)
                .unwrap();
            assert_eq!(
                got,
                &bytes[offset.min(bytes.len())..(offset + size).min(bytes.len())],
                "offset={offset}, size={size}, len={}",
                bytes.len()
            );
        }
        core.release(&op, FILE, second).unwrap();
    }
}

#[test]
fn a_cached_window_boundary_is_not_eof() {
    let bytes = read_support::pattern(WINDOW + 32);
    let (core, ctx, env) = fixture(&bytes, false);
    let op = ctx.op_context();
    let fh = core
        .open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;
    assert_eq!(core.read(&op, FILE, fh, 0, 1).unwrap(), &bytes[..1]);
    assert_eq!(
        core.read(&op, FILE, fh, (WINDOW - 10) as u64, 20).unwrap(),
        &bytes[WINDOW - 10..WINDOW + 10]
    );
    // The first window came from the cache, and the read fetched only the
    // second. A fetch up to the end asks for one byte more, to notice a file
    // that is longer than its size says.
    let window = WINDOW as u64;
    let windows = [(0, Some(window)), (window, Some(33))];
    assert_eq!(env.cas.read_ranges(), windows);
    assert_eq!(core.read(&op, FILE, fh, 100, 10).unwrap(), &bytes[100..110]);
    assert_eq!(env.cas.read_ranges().last(), Some(&(100, Some(10))));
    core.release(&op, FILE, fh).unwrap();
}

/// The bytes before the boundary are there, but a short reply would tell the
/// kernel that the file ends there.
#[test]
fn a_failed_second_window_fails_the_whole_read() {
    let bytes = read_support::pattern(WINDOW + 32);
    let (core, ctx, env) = fixture(&bytes, false);
    let op = ctx.op_context();
    let fh = core
        .open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;
    assert_eq!(core.read(&op, FILE, fh, 0, 1).unwrap(), &bytes[..1]);
    env.cas
        .inject_error(Rpc::ReadFile, LegacyError::from_errno(libc::EIO));
    let across = (WINDOW - 10) as u64;
    assert_eq!(
        core.read(&op, FILE, fh, across, 20).unwrap_err().errno(),
        libc::EIO
    );
    assert_eq!(env.cas.calls().read_file, 2);
    // The failure left the first window as it was.
    assert_eq!(core.read(&op, FILE, fh, 5, 5).unwrap(), &bytes[5..10]);
    assert_eq!(env.cas.calls().read_file, 2);
    core.release(&op, FILE, fh).unwrap();
}

#[test]
fn a_read_at_or_past_the_end_fetches_nothing() {
    let (core, ctx, env) = fixture(b"original", false);
    let op = ctx.op_context();
    let fh = core
        .open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;
    for offset in [8, 9] {
        assert_eq!(core.read(&op, FILE, fh, offset, 4).unwrap(), b"");
        assert_eq!(env.cas.calls().read_file, 0, "offset={offset}");
    }
    core.release(&op, FILE, fh).unwrap();
}

/// The kernel repeats a failed page read at once. That retry must not wait for
/// a second fetch. A later read must reach the store again.
#[test]
fn a_failed_read_can_retry_on_the_same_handle() {
    let (core, ctx, env) = fixture(b"original", false);
    let op = ctx.op_context();
    let fh = core
        .open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;
    env.cas
        .inject_error(Rpc::ReadFile, LegacyError::from_errno(libc::EIO));
    assert_eq!(
        core.read(&op, FILE, fh, 0, 8).unwrap_err().errno(),
        libc::EIO
    );
    assert_eq!(env.cas.calls().read_file, 1);
    // The store works again, so only the remembered failure can fail this.
    env.cas.clear_error(Rpc::ReadFile);
    assert_eq!(
        core.read(&op, FILE, fh, 0, 8).unwrap_err().errno(),
        libc::EIO
    );
    assert_eq!(env.cas.calls().read_file, 1);
    std::thread::sleep(AFTER_FAILURE_HOLD);
    assert_eq!(core.read(&op, FILE, fh, 0, 8).unwrap(), b"original");
    assert_eq!(env.cas.calls().read_file, 2);
    core.release(&op, FILE, fh).unwrap();
}

/// Pins a limit of the target, not a wish: it finds a handle by its number
/// alone. The production adapter must check that a handle belongs to the inode
/// before it calls the core. If this test fails, the core checks it now.
#[test]
fn the_core_accepts_a_handle_of_another_inode() {
    let (core, ctx, env) = fixture(b"first", false);
    store_file(&ctx, &env, OTHER, b"second", false);
    let op = ctx.op_context();
    let open = |ino| {
        core.open(&op, ino, OpenFlags::new(libc::O_RDONLY))
            .unwrap()
            .fh
    };
    let first = open(FILE);
    let second = open(OTHER);

    // The inode decides which bytes come back, whatever the handle.
    assert_eq!(core.read(&op, OTHER, first, 0, 6).unwrap(), b"second");
    assert_eq!(env.cas.calls().read_file, 1);

    // This takes the handle of `FILE` away and closes `OTHER`.
    core.release(&op, OTHER, first).unwrap();
    assert_eq!(
        core.read(&op, FILE, first, 0, 5).unwrap_err().errno(),
        libc::EINVAL
    );
    assert_opens(&ctx, 1);
    assert_eq!(opens(&ctx, OTHER), 0);
    // `OTHER` lost its cached bytes although its own handle is still open.
    assert_eq!(core.read(&op, OTHER, second, 0, 6).unwrap(), b"second");
    assert_eq!(env.cas.calls().read_file, 2);
}

fn assert_opens(ctx: &TestFsContext, expected: u32) {
    assert_eq!(opens(ctx, FILE), expected);
}

fn opens(ctx: &TestFsContext, ino: InodeId) -> u32 {
    let inode = ctx.inode_store().get_inode(ino).unwrap();
    let inode = inode.lock().unwrap();
    let InodeKind::File { open_count, .. } = &inode.inode_kind else {
        panic!("fixture inode must be a file");
    };
    *open_count
}

#[test]
fn the_dispatcher_propagates_read_only_adapter_errors() {
    let (core, ctx, _) = fixture(b"original", false);
    let op = ctx.op_context();
    let fh = core
        .open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;
    assert_eq!(
        core.write(&op, FILE, fh, 0, b"x").unwrap_err().errno(),
        libc::EROFS
    );
    for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_TRUNC] {
        assert_eq!(
            core.open(&op, FILE, OpenFlags::new(flags))
                .err()
                .unwrap()
                .errno(),
            libc::EROFS,
            "flags={flags:#x}"
        );
        assert_opens(&ctx, 1);
    }
    assert_eq!(core.read(&op, FILE, fh, 0, 8).unwrap(), b"original");
    assert_eq!(core.getattr(&op, FILE).unwrap().attr.size, 8);
    core.release(&op, FILE, fh).unwrap();
}

#[test]
fn only_the_final_release_evicts_the_clean_cache() {
    let (core, ctx, env) = fixture(b"cached", false);
    let op = ctx.op_context();
    let open = || {
        core.open(&op, FILE, OpenFlags::new(libc::O_RDONLY))
            .unwrap()
            .fh
    };
    let a = open();
    assert_opens(&ctx, 1);
    let b = open();
    assert_ne!(a, b);
    assert_opens(&ctx, 2);
    assert_eq!(core.read(&op, FILE, a, 0, 6).unwrap(), b"cached");
    assert_eq!(env.cas.calls().read_file, 1);
    env.cas
        .inject_error(Rpc::ReadFile, LegacyError::from_errno(libc::EIO));
    core.release(&op, FILE, a).unwrap();
    assert_opens(&ctx, 1);
    assert_eq!(core.read(&op, FILE, b, 0, 6).unwrap(), b"cached");
    assert_eq!(env.cas.calls().read_file, 1);
    core.release(&op, FILE, b).unwrap();
    assert_opens(&ctx, 0);
    let c = open();
    assert_eq!(
        core.read(&op, FILE, c, 0, 6).unwrap_err().errno(),
        libc::EIO
    );
    assert_eq!(env.cas.calls().read_file, 2);
    core.release(&op, FILE, c).unwrap();
    assert_opens(&ctx, 0);
}
