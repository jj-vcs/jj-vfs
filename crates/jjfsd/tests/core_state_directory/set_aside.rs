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

//! What each start has put into `lost-*`, compared with a recording of what
//! the default jjfsd has. Without it, only a comparison with a default jjfsd
//! that runs would tell whether a user's bytes are kept.
//!
//! * A test in which a start sets something aside has a [`Recording`]. In any
//!   other, it is a failure.
//! * If it depends on the time what that is, the test asks with [`during`].
//! * `JJFSD_RECORD_ANSWERS=1` writes the recordings, as with
//!   [`super::recorded`].

use std::cell::RefCell;

use super::rename::both_as_recorded;

/// The files in `lost-*`, by path.
type Files = [(String, Vec<u8>)];

thread_local! {
    /// While there is a [`Recording`], a line for each start: what it has
    /// found in `lost-*`, of the default jjfsd and of ours.
    static NOTES: RefCell<Option<[String; 2]>> = const { RefCell::new(None) };
}

/// Compares, at its end, what was set aside since its start.
pub(super) struct Recording(&'static str);

/// `test` is the name of the calling test.
pub(super) fn recording(test: &'static str) -> Recording {
    let before = NOTES.replace(Some(Default::default()));
    assert_eq!(before, None, "one for each test");
    Recording(test)
}

impl Drop for Recording {
    fn drop(&mut self) {
        let notes = NOTES.take().unwrap();
        if !std::thread::panicking() {
            both_as_recorded(&format!("set-aside/{}", self.0), &notes);
        }
    }
}

/// The lines of ours of a [`Recording`], without one, for what `body` starts.
pub(super) fn during<T>(body: impl FnOnce() -> T) -> (T, String) {
    let before = NOTES.replace(Some(Default::default()));
    assert_eq!(before, None, "one for each test");
    let result = body();
    let [_, ours] = NOTES.take().unwrap();
    (result, ours)
}

/// A start of ours has found `ours` in `lost-*`, and one of the default jjfsd,
/// on a copy of the same state directory, `default`.
#[track_caller]
pub(super) fn note(ours: &Files, default: &Files) {
    NOTES.with_borrow_mut(|notes| {
        let Some(notes) = notes.as_mut() else {
            assert!(ours.is_empty(), "nobody expects this in lost-*: {ours:?}");
            return;
        };
        for (notes, files) in notes.iter_mut().zip([default, ours]) {
            let files: Vec<_> = files
                .iter()
                .map(|(path, bytes)| {
                    let path = without_the_run(path.as_bytes());
                    format!("{path}={:?}", without_the_run(bytes))
                })
                .collect();
            *notes += &format!("[{}]\n", files.join(", "));
        }
    });
}

/// The names of bytes files begin with the time of the run, in nanoseconds.
fn without_the_run(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let parts = text.split_inclusive(|c: char| !c.is_ascii_digit());
    let parts = parts.map(|part| {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 19 {
            format!("<run>{}", &part[digits..])
        } else {
            part.to_owned()
        }
    });
    parts.collect()
}
