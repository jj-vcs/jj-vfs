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

//! A stop next to a FUSE mount that does not answer. A test binary of its own,
//! because every process that it starts gets stuck, too.
//!
//! A new process has copies of the descriptors of this one until it runs its
//! program. Closing one that is on a FUSE mount asks that mount, and waits.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use common::FlatFs;
use common::MountPoint;
use common::PATIENCE;
use common::can_mount;
use common::config;
use common::eventually;
use common::fusermount;
use common::mount_entry;
use core_vfs_fuse::Session;
use core_vfs_fuse::TransportError;

/// Longer than the wait for a helper in `own_mount`.
const STOP: Duration = Duration::from_secs(15);

fn mount() -> (MountPoint, Arc<FlatFs>, Session) {
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, ["file".to_owned()]));
    let session = fs.mount(&at, &config(1));
    (at, fs, session)
}

/// A reader of the number of requests that the kernel has sent to the mount at
/// `path` and that are not answered yet. The connection's number comes from
/// `/proc/self/mountinfo`, which asks the mount nothing.
fn waiting_count(path: &Path) -> impl Fn() -> u64 {
    let entry = mount_entry(path).unwrap();
    let device = entry.split(' ').nth(2).unwrap();
    let connection = device.split(':').nth(1).unwrap();
    let file = format!("/sys/fs/fuse/connections/{connection}/waiting");
    move || fs::read_to_string(&file).unwrap().trim().parse().unwrap()
}

fn stop(session: Session) -> mpsc::Receiver<Result<(), TransportError>> {
    let (done, ended) = mpsc::channel();
    thread::spawn(move || done.send(session.unmount()));
    ended
}

/// Taken by each case of [`a_stop_next_to_a_busy_mount_has_a_deadline`]:
/// shared by the cases with a file open, alone by the others. `cargo test`
/// runs them on threads of one process. There the shell that starts
/// fusermount for one case gets a copy of the file that a case with a file
/// open keeps on its busy mount, and its `exec` closes that copy: the kernel
/// waits for that mount to answer a flush, which it does not, so the unmount
/// misses its deadline (`HELPER_WAIT` in `own_mount`, which says so). The
/// cases with a file open expect just that.
static HELPER: RwLock<()> = RwLock::new(());

/// One test for each case: a stop that has to wait for the helper takes 11 s.
mod a_stop_next_to_a_busy_mount_has_a_deadline {
    #[test]
    fn of_the_other_mount() {
        super::stop_next_to_a_busy_mount(false, false);
    }

    #[test]
    fn of_the_busy_mount() {
        super::stop_next_to_a_busy_mount(false, true);
    }

    #[test]
    fn of_the_other_mount_with_a_file_open() {
        super::stop_next_to_a_busy_mount(true, false);
    }

    #[test]
    fn of_the_busy_mount_with_a_file_open() {
        super::stop_next_to_a_busy_mount(true, true);
    }
}

fn stop_next_to_a_busy_mount(has_file: bool, stops_itself: bool) {
    if !can_mount() {
        return;
    }
    let (_shared, _alone) = if has_file {
        let shared = HELPER.read().unwrap_or_else(PoisonError::into_inner);
        (Some(shared), None)
    } else {
        let alone = HELPER.write().unwrap_or_else(PoisonError::into_inner);
        (None, Some(alone))
    };
    let (busy_at, busy, busy_session) = mount();
    let (other_at, _other, other_session) = mount();
    let file = has_file.then(|| File::open(busy_at.path.join("file")).unwrap());
    let waiting = waiting_count(&busy_at.path);
    busy.update(|state| state.busy = true);
    let mut stat = Command::new("stat")
        .arg("-f")
        .arg(&busy_at.path)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(busy.wait("statfs", |state| state.calls.contains_key("statfs")));
    let (at, stopped, rest) = if stops_itself {
        (&busy_at.path, busy_session, other_session)
    } else {
        (&other_at.path, other_session, busy_session)
    };
    let asked = (waiting(), busy.state().calls.clone());
    let start = Instant::now();
    let ended = stop(stopped);
    // Root needs no helper.
    let needs_helper = busy_at.owner.0 != 0;
    if has_file && needs_helper {
        let refused = ended.recv_timeout(STOP).unwrap().unwrap_err();
        assert!(matches!(refused, TransportError::Unmount(_)), "{refused}");
        let kind = refused.into_io().kind();
        assert_eq!(kind, std::io::ErrorKind::TimedOut);
    } else {
        eventually("the unmount", || mount_entry(at).is_none());
        // The stop asked the busy mount nothing: a request would wait
        // in the kernel, and count there, until the mount answers.
        // This holds however slow the machine is.
        let now = (waiting(), busy.state().calls.clone());
        assert_eq!(now, asked);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    busy.update(|state| state.busy = false);
    assert!(stat.wait().unwrap().success());
    drop(file);
    if has_file && needs_helper {
        // The helper is free now. By this time the path could belong
        // to someone else, so it must leave the mount alone.
        thread::sleep(Duration::from_secs(1));
        assert!(mount_entry(at).is_some(), "unmounted too late");
        fusermount("-uz", at);
    } else {
        ended.recv_timeout(PATIENCE).unwrap().unwrap();
    }
    rest.unmount().unwrap();
}
