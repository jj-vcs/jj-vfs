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

//! What a caller hears of a session that ended with an error. No mount can be
//! made to give each of these, so the test stands in for the session thread.
//! And the last step of a process whose mount is still in use.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::InodeId;

use super::within;
use crate::Invalidator;
use crate::Left;
use crate::TransportError;
use crate::invalidate::Target;
use crate::own_mount::on_an_older_kernel::common::FlatFs;
use crate::own_mount::on_an_older_kernel::common::MountPoint;
use crate::own_mount::on_an_older_kernel::common::PATIENCE;
use crate::own_mount::on_an_older_kernel::common::can_mount;
use crate::own_mount::on_an_older_kernel::common::config;
use crate::own_mount::on_an_older_kernel::common::fusermount;

#[test]
fn an_error_that_ended_the_session_reaches_the_caller_with_its_errno() {
    if !can_mount() {
        return;
    }
    let errnos = [libc::EIO, libc::EBADF, libc::ENODEV, libc::EPERM].map(Some);
    for errno in errnos.into_iter().chain([None]) {
        let at = MountPoint::new();
        let fs = Arc::new(FlatFs::new(at.owner, []));
        let mut session = fs.mount(&at, &config(1));
        let (done, finished) = mpsc::channel();
        let real = std::mem::replace(&mut session.finished, finished);
        // Lazily: a program may look at the new mount, as a test of a dead
        // mount does at every mount with the numbers of its own, and then a
        // plain unmount fails with EBUSY. The session ends once it lets go.
        fusermount("-uz", &at.path);
        real.recv_timeout(PATIENCE).unwrap().unwrap();
        let error = errno.map_or_else(|| io::Error::other("x"), io::Error::from_raw_os_error);
        done.send(Err(error)).unwrap();
        match session.join() {
            Err(TransportError::Session(error)) => {
                assert_eq!(error.raw_os_error(), errno);
                let expected = errno.unwrap_or(libc::EIO);
                let error = VfsError::from(TransportError::Session(error));
                assert_eq!(error.errno(), expected);
            }
            other => panic!("{errno:?}: {other:?}"),
        }
    }
}

/// Stands for a kernel that forgets a name only when the mount is dead.
struct UntilDead(PathBuf, mpsc::Sender<()>);

impl Target for UntilDead {
    fn entry(&self, _: InodeId, _: &OsStr) -> VfsResult<()> {
        let _ = self.1.send(());
        while fs::metadata(&self.0).is_ok() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn inode(&self, _: InodeId, _: i64, _: i64) -> VfsResult<()> {
        Ok(())
    }
}

#[test]
fn only_a_kernel_that_waits_costs_the_programs_their_mount() {
    if !can_mount() {
        return;
    }
    let short = Duration::from_millis(200);
    for (waits, has_the_file) in [(false, true), (true, true), (true, false)] {
        let case = format!("waits: {waits}, has the file: {has_the_file}");
        let at = MountPoint::new();
        let fs = Arc::new(FlatFs::new(at.owner, []));
        let session = fs.mount(&at, &config(1));
        let invalidator = Invalidator::new();
        let (asked, waiting) = mpsc::channel();
        let kernel = UntilDead(at.path.clone(), asked);
        invalidator.attach(kernel).unwrap();
        let mut leaving = session.leaving(&invalidator).unwrap();
        if !has_the_file {
            leaving.abort.number = u32::MAX;
        }
        if waits {
            invalidator.entry(InodeId::ROOT, OsStr::new("name"));
            waiting.recv_timeout(PATIENCE).unwrap();
        }
        let left = leaving.end(if has_the_file && waits {
            PATIENCE / 4
        } else {
            short
        });
        let lives = fs::metadata(&at.path).is_ok();
        match left {
            Left::Free => assert!(!waits && lives, "{case}"),
            Left::Aborted => assert!(waits && has_the_file && !lives, "{case}"),
            Left::Stuck { by_hand, error } => {
                assert!(waits && !has_the_file && lives, "{case}: {error}");
                assert_eq!(error.kind(), io::ErrorKind::NotFound, "{case}");
                assert!(by_hand.ends_with(format!("{}/abort", u32::MAX)), "{case}");
            }
        }
        session.unmount().unwrap();
    }
}

#[test]
fn a_value_in_time_reaches_the_caller_and_not_late() {
    let (tell, told) = mpsc::channel();
    assert_eq!(
        within(PATIENCE, || 7, move |value| tell.send(value).unwrap()).unwrap(),
        7
    );
    // `late` is dropped uncalled when the thread ends.
    assert_eq!(
        told.recv_timeout(PATIENCE),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn a_late_value_times_out_and_reaches_late_once() {
    let (release, released) = mpsc::channel::<()>();
    let (tell, told) = mpsc::channel();
    let waited = within(
        Duration::from_millis(50),
        move || released.recv_timeout(PATIENCE).map(|()| 7),
        move |value| tell.send(value).unwrap(),
    );
    assert_eq!(waited.unwrap_err().kind(), io::ErrorKind::TimedOut);
    release.send(()).unwrap();
    assert_eq!(told.recv_timeout(PATIENCE), Ok(Ok(7)));
    assert_eq!(
        told.recv_timeout(PATIENCE),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}
