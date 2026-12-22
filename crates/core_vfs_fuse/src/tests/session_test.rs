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

use std::io;
use std::sync::Arc;
use std::sync::mpsc;

use core_vfs::core_vfs::error::VfsError;

use crate::TransportError;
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
