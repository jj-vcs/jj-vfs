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

//! The switch that makes the mount refuse changes, for a jj-daemon with
//! another version of jj-lib.

use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::types::TimeOrNow;

use super::super::super::workspace::AttrChanges;
use super::*;
use crate::core_backends::Reply;
use crate::core_backends::S_IFREG;

fn control(files: &Files) -> WorkspaceControl {
    WorkspaceControl::new(
        files.f.workspace.clone(),
        files.overlay.clone(),
        Box::new(Kernel::default()),
    )
}

/// The error of each kind of change, `fh` being open on the file `a`.
fn attempts(files: &Files, fh: FileHandle) -> Vec<(&'static str, Option<i32>)> {
    let (ws, op, root) = (&files.f.workspace, &files.f.op, InodeId::ROOT);
    let (a, b, dir) = (files.find("a"), files.find("dir/b"), files.find("dir"));
    let flags = OpenFlags::new(libc::O_RDWR);
    let with = |flag| OpenFlags::new(libc::O_RDWR | flag);
    let name = OsStr::new;
    let set = |ino, fh, changes| ws.setattr(op, ino, fh, changes).wait().map(drop);
    let size = |size| AttrChanges {
        size: Some(size),
        ..AttrChanges::default()
    };
    let mode = || AttrChanges {
        perm: Some(0o755),
        ..AttrChanges::default()
    };
    let time = AttrChanges {
        mtime: Some(TimeOrNow::SpecificTime(SystemTime::now())),
        ..AttrChanges::default()
    };
    let none = RenameFlags::empty();
    let exchange = RenameFlags::EXCHANGE;
    let results = [
        (
            "write",
            ws.write(op, a, fh, 0, b"no", flags).wait().map(drop),
        ),
        ("append", {
            let written = ws.write(op, a, fh, 0, b"no", with(libc::O_APPEND));
            written.wait().map(drop)
        }),
        ("fallocate", ws.fallocate(op, a, fh, 0, 9, 0)),
        ("ftruncate", set(a, Some(fh), size(1))),
        ("truncate", set(b, None, size(1))),
        ("chmod", set(a, None, mode())),
        ("chmod of a directory", set(dir, None, mode())),
        ("utimes", set(b, None, time)),
        (
            "open with O_TRUNC",
            ws.open(op, b, with(libc::O_TRUNC)).map(drop),
        ),
        ("create", {
            let made = ws.create(op, root, name("new"), 0o644, flags);
            made.wait().map(drop)
        }),
        ("mknod", {
            let made = ws.mknod(op, root, name("new"), S_IFREG | 0o644);
            made.wait().map(drop)
        }),
        (
            "mkdir",
            ws.mkdir(op, root, name("new"), 0o755).wait().map(drop),
        ),
        ("symlink", {
            let made = ws.symlink(op, root, name("new"), name("a"));
            made.wait().map(drop)
        }),
        ("link", ws.link(op, a, root, name("new")).wait().map(drop)),
        ("unlink", ws.unlink(op, root, name("a")).wait()),
        ("rmdir", ws.rmdir(op, root, name("dir")).wait()),
        ("rename", {
            ws.rename(op, root, name("a"), dir, name("new"), none)
                .wait()
        }),
        ("exchange", {
            ws.rename(op, root, name("a"), dir, name("b"), exchange)
                .wait()
        }),
    ];
    let errno = |result: VfsResult<()>| result.err().map(|error| error.errno());
    results.map(|(what, result)| (what, errno(result))).into()
}

#[test]
fn every_kind_of_change_is_refused_and_reads_go_on() {
    for dirty in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::start(dir.path());
        if dirty {
            files.write("a", 0, b"NEW");
        }
        let control = control(&files);
        let (ws, op, a) = (&files.f.workspace, &files.f.op, files.find("a"));
        let fh = ws.open(op, a, OpenFlags::new(libc::O_RDWR)).unwrap().fh;
        control.set_read_only(true);
        for (what, errno) in attempts(&files, fh) {
            assert_eq!(errno, Some(libc::EROFS), "{what}, dirty: {dirty}");
        }
        assert_eq!(files.content("a"), if dirty { "NEW a" } else { "old a" });
        assert_eq!(files.content("dir/b"), "old b");
        assert!(!files.is_there(InodeId::ROOT, "new"));
        assert_eq!(control.has_dirty_entries(), dirty);
        assert_eq!(control.unsaved_changes(), Some(usize::from(dirty)));
        // jj-daemon's own requests are no changes of a program.
        let expected = if dirty {
            map([("a", "NEW a")])
        } else {
            map([])
        };
        assert_eq!(files.reported(&files.snapshot().unwrap()), expected);

        control.set_read_only(false);
        let written = ws.write(op, a, fh, 0, b"AND", OpenFlags::new(libc::O_RDWR));
        assert_eq!(written.wait().unwrap(), 3);
        files.create("", "new", b"new");
        assert_eq!(control.unsaved_changes(), Some(2));
        ws.release(op, a, fh).unwrap();
    }
}

/// So whoever looks for changes after the switch finds it.
#[test]
fn the_switch_waits_for_a_change_that_has_begun() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let control = control(&files);
    let (at_it, begun) = mpsc::channel();
    let (go_on, goes_on) = mpsc::channel::<()>();
    let goes_on = Mutex::new(goes_on);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "symlink:recorded" {
            at_it.send(()).unwrap();
            goes_on.lock().unwrap().recv_timeout(SOON).unwrap();
        }
    })));
    std::thread::scope(|scope| {
        let change = scope.spawn(|| files.symlink("new", "a"));
        begun.recv_timeout(SOON).unwrap();
        let switch = scope.spawn(|| {
            control.set_read_only(true);
            control.has_dirty_entries()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!switch.is_finished());
        go_on.send(()).unwrap();
        assert!(switch.join().unwrap(), "the change is not seen");
        change.join().unwrap();
    });
    files.overlay.set_test_hook(None);
    files.find("new");
}

/// It has begun, but nothing of it is done or answered.
#[test]
fn a_write_that_still_reads_the_content_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let control = control(&files);
    let (ws, op, a) = (&files.f.workspace, &files.f.op, files.find("a"));
    let flags = OpenFlags::new(libc::O_RDWR);
    let fh = ws.open(op, a, flags).unwrap().fh;
    let written = ws.write(op, a, fh, 0, b"NEW", flags);
    assert!(matches!(written, Reply::Pending(_)));
    control.set_read_only(true);
    assert_eq!(written.wait().unwrap_err().errno(), libc::EROFS);
    assert!(!control.has_dirty_entries());
    assert_eq!(files.content("a"), "old a");
    ws.release(op, a, fh).unwrap();
}

/// The count of a stop is over then, so nobody would tell of a later change.
#[test]
fn good_settings_do_not_lift_what_a_stop_ended() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let control = control(&files);
    files.f.workspace.refuse_changes_for_good();
    control.set_read_only(true);
    control.set_read_only(false);
    let refused = files.unlink("", "a").unwrap_err();
    assert_eq!(refused.errno(), libc::EROFS);
    assert!(!control.has_dirty_entries());
}

/// Nobody knows what the change left half done, whatever jj-daemon runs.
#[test]
fn good_settings_do_not_lift_what_a_panic_ended() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let control = control(&files);
    files.overlay.set_test_hook(Some(Arc::new(|point| {
        assert_ne!(point, "remove:begin", "on purpose");
    })));
    files.unlink("dir", "b").unwrap_err();
    files.overlay.set_test_hook(None);
    let refused = || files.unlink("", "a").unwrap_err().errno();
    assert_eq!(refused(), libc::EROFS);
    control.set_read_only(true);
    control.set_read_only(false);
    assert_eq!(refused(), libc::EROFS);
    files.snapshot().unwrap_err();
}
