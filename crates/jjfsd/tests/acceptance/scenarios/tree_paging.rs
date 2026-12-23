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

//! A directory that jj-daemon sends in several pages, and symlink targets
//! that come with the directory.
//!
//! From the protocol (`ReadTreeRequest`, `ReadTreeResponse`, `SymlinkEntry`):
//! jj-daemon may return fewer entries than there are; the client asks on with
//! the token it got, until one is empty; "tokens are opaque and valid only for
//! the same tree_id"; and jjfsd asks for a symlink's target only when the
//! entry has none. The fake refuses a token it did not make for that tree. A
//! page that hands back the token it was asked with never ends; that the read
//! then fails with `EIO` instead of showing a part follows from "any failure
//! to fetch one is EIO".

use std::fs;
use std::time::Duration;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

const WIDE: usize = 25;

fn wide(prefix: &str) -> Vec<String> {
    (0..WIDE).map(|n| format!("{prefix}{n:02}")).collect()
}

fn tree() -> Tree {
    let mut tree = Tree::new()
        .symlink("wide/link", "../top")
        .file("top", "top");
    for name in wide("f") {
        tree = tree.file(&format!("wide/{name}"), name);
    }
    for name in wide("g") {
        tree = tree.file(&format!("other/{name}"), name);
    }
    tree
}

#[test]
fn tree_paging() {
    harness::run_reading("tree_paging", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &tree());
        *subject.fake().read_tree_page.lock().unwrap() = Some(4);
        *subject.fake().inline_targets.lock().unwrap() = true;

        // Two directories at once, so that a token of one used for the other
        // would show.
        let readers = ["wide", "other"].map(|name| {
            let path = subject.join(name);
            std::thread::spawn(move || observe::listing(&path))
        });
        let [seen_wide, seen_other] = readers.map(|reader| reader.join().unwrap());
        let mut expected = wide("f");
        expected.push("link".to_owned());
        check_eq!(seen_wide.unwrap(), expected, "a directory of 7 pages");
        check_eq!(seen_other.unwrap(), wide("g"), "another one");
        // The last page is as good as the first.
        check_eq!(
            fs::read(subject.join("wide/f24")).ok(),
            Some(b"f24".to_vec()),
            "a file of a later page"
        );
        check_eq!(
            fs::symlink_metadata(subject.join("wide/f99"))
                .err()
                .and_then(|error| error.raw_os_error()),
            Some(libc::ENOENT),
            "a name on no page"
        );

        check_eq!(
            fs::read_link(subject.join("wide/link")).ok(),
            Some("../top".into()),
            "the target that came with the directory"
        );
        let seen = subject.fake().seen();
        check!(
            !seen.iter().any(|call| call.starts_with("read_symlink")),
            "a target was asked for that jjfsd had: {seen:?}"
        );

        if harness::takes_changes("a checkout, which reads pages too") {
            // A checkout reads pages too.
            let next = tree().file("wide/f24", "new").without("wide/f00");
            subject.checkout_strict(&next).expect("the checkout");
            expected.remove(0);
            check_eq!(
                observe::listing(&subject.join("wide")).unwrap(),
                expected,
                "the directory after the checkout"
            );
            check_eq!(
                fs::read(subject.join("wide/f24")).ok(),
                Some(b"new".to_vec()),
                "a file of a later page after the checkout"
            );
        }
        drop(subject);

        // A token that leads nowhere: no part of the directory is shown as if
        // it were all of it, and the read ends.
        let subject = Subject::start(implementation, &tree());
        *subject.fake().read_tree_page.lock().unwrap() = Some(4);
        *subject.fake().repeat_page_token.lock().unwrap() = true;
        let path = subject.join("wide");
        let failed = observe::within(Duration::from_secs(60), "a repeated token", move || {
            observe::errno(observe::listing(&path))
        });
        check_eq!(failed, Some(libc::EIO), "a directory whose pages repeat");
    });
}
