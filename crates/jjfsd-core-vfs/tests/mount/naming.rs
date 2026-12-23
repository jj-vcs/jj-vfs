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

//! Names that come and go with `--writable`, next to the default jjfsd.

use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::fixture::workspace_tree;
use crate::jjfsd_guard::Jjfsd;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::writable::shown;
use crate::writable::start;

/// Removes files in every way that programs do. Returns what each
/// attempt gave: an errno, or 0.
fn change_names(mount: &Path) -> Vec<(&'static str, i32)> {
    let at = |name: &str| mount.join(name);
    // A file lives on without its name.
    let nameless = |name: &str| -> io::Result<()> {
        let mut file = File::options().read(true).write(true).open(at(name))?;
        fs::remove_file(at(name))?;
        file.write_all(b"still here")?;
        assert_eq!(file.metadata()?.nlink(), 0);
        let mut again = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        let mut read = Vec::new();
        again.read_to_end(&mut read)?;
        assert!(read.starts_with(b"still here"));
        assert!(!at(name).exists());
        Ok(())
    };
    let removed = |name: &str| fs::remove_file(at(name));
    let results = [
        ("unlink", removed("src/lib.rs")),
        ("unlink a symlink", removed("link")),
        ("unlink an ignored file", removed("target/out")),
        ("unlink nothing", removed("none")),
        ("unlink a directory", unlink(&at("src"))),
        ("unlink .jj", unlink(&at(".jj"))),
        ("unlink in .jj", removed(".jj/working_copy/type")),
        ("a tracked file without a name", nameless("a.txt")),
    ];
    let errno = |result: io::Result<()>| result.err().map_or(0, |it| it.raw_os_error().unwrap());
    let results = results.map(|(what, result)| (what, errno(result)));
    results.to_vec()
}

/// `fs::remove_file` looks at the kind first on some systems.
fn unlink(path: &Path) -> io::Result<()> {
    rustix::fs::unlink(path).map_err(io::Error::from)
}

fn kill(mut jjfsd: Jjfsd) {
    jjfsd.kill().unwrap();
}

#[test]
fn names_change_as_with_the_default_jjfsd_and_stay_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let mut seen = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = crate::writing::with_an_ignored_file(&server);
        let begin = || match which {
            Which::Legacy => place.start(which, &server),
            Which::CoreVfs => start(&place, &server),
        };
        let jjfsd = begin();
        let results = change_names(&place.mount());
        let now = shown(&place);
        kill(jjfsd);
        let jjfsd = begin();
        let after = shown(&place);
        kill(jjfsd);
        // The other one finds the same.
        let other = match which {
            Which::Legacy => start(&place, &server),
            Which::CoreVfs => place.start(Which::Legacy, &server),
        };
        assert_eq!(shown(&place), after, "{which:?}");
        kill(other);
        seen.push((results, now, after));
    }
    let [legacy, ours] = &seen[..] else {
        unreachable!()
    };
    assert_eq!(ours.0, legacy.0);
    assert_eq!(ours.1, legacy.1);
    // Both have the same here, as no new or edited file is among it.
    assert_eq!(ours.2, legacy.2);
}
