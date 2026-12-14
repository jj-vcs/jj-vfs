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

//! What a jj-lib version mismatch on a re-attach does to the writes of a real
//! mount (the overlay and `VfsCore`, no kernel): none that was acknowledged is
//! lost. A mount without unsaved changes stops taking writes before it checks
//! that it is clean, so none lands between that check and the unmount; a mount
//! with unsaved changes turns read-only and keeps them.

mod grpc_common;
mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::Filesystem;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use grpc_common::Daemon;
use grpc_common::SettingsReply;
use jjfsd::cas::TreeId;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::checkout::JjControlHandler;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::ControlOptions;
use jjfsd::control::SnapshotOutcome;
use jjfsd::control::run_control_with;
use jjfsd::read_only::GatedFilesystem;
use jjfsd::settings::SettingsHandle;
use jjfsd_proto::v1alpha;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToClient;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromClient;
use tokio::task::JoinHandle;
use write_support::owner;
use write_support::workspace;
use write_support_dirs::Mount;

type Hook = Box<dyn FnOnce() + Send>;

/// The real handler, with a seam: `hook` runs after the n-th (from 0) call of
/// `has_dirty_entries` has computed its answer, which is where a write can land
/// between "the workspace is clean" and what the caller does next.
struct SeamHandler {
    inner: Arc<JjControlHandler>,
    calls: AtomicUsize,
    hook: Mutex<Option<(usize, Hook)>>,
}

impl ControlHandler for SeamHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        self.inner.snapshot()
    }

    fn checkout(&self, root: &TreeId, keep: Option<u64>) -> Result<(), ControlFailure> {
        self.inner.checkout(root, keep)
    }

    fn current_root(&self) -> TreeId {
        self.inner.current_root()
    }

    fn unsaved_changes(&self) -> Option<usize> {
        self.inner.unsaved_changes()
    }

    fn set_read_only(&self, read_only: bool) {
        self.inner.set_read_only(read_only);
    }

    fn has_dirty_entries(&self) -> bool {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.inner.has_dirty_entries();
        let mut hook = self.hook.lock().unwrap();
        if hook.as_ref().is_some_and(|(at, _)| *at == call) {
            (hook.take().unwrap().1)();
        }
        answer
    }
}

fn options(settings: &SettingsHandle) -> ControlOptions {
    ControlOptions {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(100),
        error_backoff_max: Duration::from_millis(300),
        open_timeout: Duration::from_secs(2),
        attach_timeout: Duration::from_secs(2),
        stable_after: Duration::from_millis(100),
        handler_wait: Duration::from_secs(2),
        settings_timeout: Duration::from_millis(300),
        settings: settings.clone(),
        ..ControlOptions::default()
    }
}

/// Creates `name` in the root and writes `bytes`: the error of the first
/// step that fails, or the number of bytes written.
fn write_new_file(fs: &dyn Filesystem, name: &str, bytes: &[u8]) -> VfsResult<u32> {
    let (attr, opened) = fs.create(
        owner(),
        INodeNo::ROOT,
        name.as_ref(),
        0o100644,
        0o022,
        OpenFlags::new(libc::O_RDWR),
    )?;
    fs.write(owner(), attr.ino, opened.fh, 0, bytes)
}

fn errno_of<T: std::fmt::Debug>(result: VfsResult<T>) -> i32 {
    result.expect_err("the change was acknowledged").errno()
}

/// A real mount behind the gate, the real handler behind a seam, and the
/// control loop against a fake jj-daemon.
struct Rig {
    /// What the FUSE adapter drives: every change goes through the gate.
    fs: Arc<GatedFilesystem>,
    handler: Arc<JjControlHandler>,
    seam: Arc<SeamHandler>,
    daemon: Daemon,
    settings: SettingsHandle,
    runtime: tokio::runtime::Runtime,
    task: Option<JoinHandle<VfsResult<()>>>,
    receiver: Option<jjfsd::control::DirtyReceiver>,
    /// Keeps the mount's own runtime and state directory alive.
    _env: (tokio::runtime::Runtime, tempfile::TempDir),
}

/// A mount holding one unsaved write, `keep.txt`, if `dirty`; the fake
/// answers the attaches with `replies`, in order.
fn rig(dirty: bool, replies: Vec<SettingsReply>) -> Rig {
    let mount = Mount::fixture();
    let handler = Arc::new(mount.handler());
    let fs = Arc::new(GatedFilesystem::new(mount.fs.clone(), handler.write_gate()));
    if dirty {
        write_new_file(&*fs, "keep.txt", b"not snapshotted\n").unwrap();
    }
    let Mount { env, .. } = mount;
    let write_support::Env {
        receiver,
        rt,
        state_dir,
        ..
    } = env;
    let seam = Arc::new(SeamHandler {
        inner: handler.clone(),
        calls: AtomicUsize::new(0),
        hook: Mutex::new(None),
    });
    let daemon = Daemon::start();
    daemon.fake.settings_replies.lock().unwrap().extend(replies);
    Rig {
        fs,
        handler,
        seam,
        daemon,
        settings: SettingsHandle::new(),
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
        task: None,
        receiver: Some(receiver),
        _env: (rt, state_dir),
    }
}

impl Rig {
    /// Starts the control loop.
    fn start(&mut self) {
        let socket = self.daemon.socket.clone();
        let seam = self.seam.clone();
        let settings = self.settings.clone();
        let receiver = self.receiver.take().unwrap();
        self.task = Some(self.runtime.spawn(async move {
            let channel = GrpcCasClient::connect(&socket).await.unwrap().channel();
            run_control_with(channel, workspace(), seam, receiver, options(&settings)).await
        }));
    }

    /// The first attach, good, then its stream broken: the next attach gets
    /// the second reply.
    async fn first_attach_then_break(&mut self) {
        let mut first = self.daemon.next_session().await;
        first.next().await;
        self.settings
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .unwrap();
        first.break_stream();
    }

    async fn ended(&mut self) -> VfsResult<()> {
        tokio::time::timeout(Duration::from_secs(5), self.task.as_mut().unwrap())
            .await
            .expect("the control loop did not end")
            .unwrap()
    }

    fn running(&mut self) -> bool {
        !self.task.as_ref().unwrap().is_finished()
    }
}

fn snapshot_request(request_id: u64) -> v1alpha::ControlFromDaemon {
    v1alpha::ControlFromDaemon {
        msg: Some(ToClient::SnapshotRequest(v1alpha::SnapshotRequest {
            request_id,
            workspace: Some(v1alpha::WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: "default".to_owned(),
            }),
        })),
        ..Default::default()
    }
}

#[test]
fn a_write_between_the_clean_check_and_the_unmount_is_not_acknowledged() {
    let mut rig = rig(
        false,
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::version("0.0.1"),
        ],
    );
    let outcome: Arc<Mutex<Option<VfsResult<u32>>>> = Arc::default();
    // Attach 1 is call 0 of `has_dirty_entries`, attach 2 (the mismatch) call
    // 1, and the check that follows it call 2.
    *rig.seam.hook.lock().unwrap() = Some((2, {
        let outcome = outcome.clone();
        let fs = rig.fs.clone();
        Box::new(move || {
            *outcome.lock().unwrap() = Some(write_new_file(&*fs, "late.txt", b"late\n"));
        })
    }));
    rig.start();
    let runtime = rig.runtime.handle().clone();
    let error = runtime.block_on(async {
        rig.first_attach_then_break().await;
        let _second = rig.daemon.next_session().await;
        rig.ended()
            .await
            .expect_err("a clean mount ends on the mismatch")
    });
    let message = error.to_string();
    assert!(
        message.contains("0.0.1") && message.contains(jjfsd::settings::JJ_LIB_VERSION),
        "{message}"
    );
    assert!(
        message.contains("Upgrade jj-daemon and jjfsd together and restart them together"),
        "{message}"
    );
    // The write that landed after the check is refused: nothing was
    // acknowledged, so the unmount that follows loses nothing.
    let written = outcome.lock().unwrap().take().expect("the seam ran");
    assert_eq!(errno_of(written), libc::EROFS);
    assert!(
        !rig.handler.has_dirty_entries(),
        "a write was acknowledged after the workspace was found clean"
    );
}

#[test]
fn a_mismatch_on_reattach_makes_a_mount_with_unsaved_writes_read_only() {
    // The third attach gets no settings, so the mount stays mismatched while
    // the test looks.
    let mut rig = rig(
        true,
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::version("0.0.1"),
            SettingsReply::Never,
        ],
    );
    rig.start();
    let runtime = rig.runtime.handle().clone();
    runtime.block_on(async {
        rig.first_attach_then_break().await;
        let _second = rig.daemon.next_session().await;
        // The third attach comes after the loop dealt with the mismatch.
        let _third = rig.daemon.next_session().await;
    });
    assert!(rig.running(), "the control loop ended");
    let fs = &*rig.fs;
    let root = INodeNo::ROOT;
    let keep = fs.lookup(owner(), root, "keep.txt".as_ref()).unwrap();
    let a = fs.lookup(owner(), root, "a.txt".as_ref()).unwrap();
    let src = fs.lookup(owner(), root, "src".as_ref()).unwrap();
    let flags = OpenFlags::new(libc::O_RDWR);

    // Every kind of change fails with EROFS.
    assert_eq!(errno_of(write_new_file(fs, "new.txt", b"x")), libc::EROFS);
    let fh = fs.open(owner(), keep.ino, flags).unwrap().fh;
    assert_eq!(
        errno_of(fs.write(owner(), keep.ino, fh, 0, b"more")),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.append(owner(), keep.ino, fh, 0, b"more")),
        libc::EROFS
    );
    let truncate = SetAttrRequest {
        size: Some(0),
        ..Default::default()
    };
    assert_eq!(
        errno_of(fs.setattr(owner(), keep.ino, Some(fh), truncate)),
        libc::EROFS
    );
    let chmod = SetAttrRequest {
        perm: Some(0o755),
        ..Default::default()
    };
    assert_eq!(
        errno_of(fs.setattr(owner(), a.ino, None, chmod)),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.fallocate(owner(), keep.ino, fh, 0, 10, 0)),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.mkdir(owner(), root, "d".as_ref(), 0o40755, 0o022)),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.symlink(owner(), root, "l".as_ref(), "a.txt".as_ref())),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.mknod(owner(), root, "n".as_ref(), 0o100644, 0o022, 0)),
        libc::EROFS
    );
    // `link` is a change too: ungated, the core would answer EPERM here.
    assert_eq!(
        errno_of(fs.link(owner(), a.ino, root, "hard".as_ref())),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.rename(
            owner(),
            root,
            "a.txt".as_ref(),
            root,
            "b.txt".as_ref(),
            RenameFlags::new(0)
        )),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.unlink(owner(), root, "a.txt".as_ref())),
        libc::EROFS
    );
    assert_eq!(
        errno_of(fs.rmdir(owner(), src.ino, "deep".as_ref())),
        libc::EROFS
    );

    // Reads work, the unsaved write is still there and readable, and
    // nothing the refused changes aimed at happened.
    assert_eq!(
        fs.read(owner(), keep.ino, fh, 0, 100).unwrap(),
        b"not snapshotted\n"
    );
    let opened = fs
        .open(owner(), a.ino, OpenFlags::new(libc::O_RDONLY))
        .unwrap();
    assert_eq!(
        fs.read(owner(), a.ino, opened.fh, 0, 100).unwrap(),
        b"alpha"
    );
    assert!(fs.lookup(owner(), root, "new.txt".as_ref()).is_err());
    assert!(fs.lookup(owner(), root, "b.txt".as_ref()).is_err());
    assert!(rig.handler.has_dirty_entries());
    assert_eq!(rig.handler.unsaved_changes(), Some(1));
}

#[test]
fn a_matching_jj_daemon_takes_the_unsaved_writes_and_lifts_the_read_only_state() {
    let mut rig = rig(
        true,
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::version("0.0.1"),
            SettingsReply::good(&[("third", "three\n")]),
        ],
    );
    rig.start();
    let runtime = rig.runtime.handle().clone();
    runtime.block_on(async {
        rig.first_attach_then_break().await;
        let _second = rig.daemon.next_session().await;
        let mut third = rig.daemon.next_session().await;
        third.next().await;
        // The unsaved write survived the mismatch and is what the snapshot of
        // the matching attach reports.
        third.send(snapshot_request(1));
        let result = loop {
            match third.next().await.msg {
                Some(FromClient::SnapshotResult(result)) => break result,
                _ => continue,
            }
        };
        let paths: Vec<_> = result
            .entries
            .iter()
            .map(|entry| entry.repo_path.as_str())
            .collect();
        assert_eq!(paths, ["keep.txt"]);
    });
    // The snapshot is served only after the good settings lifted the state.
    assert!(rig.running());
    write_new_file(&*rig.fs, "after.txt", b"written after\n").unwrap();
    assert!(rig.handler.has_dirty_entries());
}
