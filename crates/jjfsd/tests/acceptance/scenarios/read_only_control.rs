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
//! Read-only mode after a jj-lib mismatch: once jj-daemon names another
//! jj-lib version, jjfsd refuses writes with `EROFS` (also covered by
//! `read_only_on_mismatch`), and reads of the unsaved write continue.
//!
//! What legacy does with the control stream meanwhile (it closes it, so no
//! snapshot or checkout can be asked for) is intentionally not asserted: it
//! is not a design promise, and another implementation may keep the stream
//! open and refuse operations instead.

use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

#[test]
fn read_only_control() {
    harness::run("read_only_control", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &workspace_tree());
        fs::write(subject.join("a.txt"), "before").unwrap();

        subject.break_stream_with_version_mismatch("0.0.1");
        check_eq!(
            observe::errno(fs::write(subject.join("refused.txt"), "x")),
            Some(libc::EROFS),
            "a write in read-only mode"
        );
        check_eq!(
            observe::errno(fs::write(subject.join("a.txt"), "after")),
            Some(libc::EROFS),
            "an overwrite in read-only mode"
        );

        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"before".to_vec()),
            "the unsaved write is still read"
        );
        subject.leaves_unretired_changes("the write from before the mount became read-only");
    });
}
